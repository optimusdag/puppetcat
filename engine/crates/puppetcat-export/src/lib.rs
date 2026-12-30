// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Rendering a timeline to a file.
//!
//! This is the seam where a flattened clip list becomes the engine's
//! `puppetcat_core::Timeline`, and from there the engine decides everything -
//! what is on screen (`puppetcat-render`), what the sound means
//! (`puppetcat_media::audio`), and how bytes move (`puppetcat-media`). Transition
//! semantics resolve here too: by the time the picture and sound paths read
//! the clip list, transitions have already become overlaps, opacity ramps and
//! fade filters.
//!
//! It lives in the engine so the CLI, the host and the window render one
//! way, and so the doctrine holds: the host adds a destination and reports
//! progress, nothing more.
//!
//! Picture is composited frame by frame - on the GPU when the `gpu` feature
//! is on and the machine has one, with the CPU compositor as the
//! always-correct fallback. Sound is planned by the engine as one FFmpeg
//! filtergraph and mixed in a single pass.

pub mod chains;
pub mod flatten;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use puppetcat_core::SpeedCurve;
use puppetcat_core::animate::Animation;
use puppetcat_core::frame::Frame;
use puppetcat_core::shader::ShaderPass;
use puppetcat_core::time::{FrameRate, Rational};
use puppetcat_core::timeline::{
    Clip, ClipId, MediaRef, Motion, MotionKind, Timeline, Track, TrackKind, Transform,
};
use puppetcat_effects::Catalogue;
use puppetcat_media::audio::{self, AudioClip};
use puppetcat_media::{DecodeOptions, Decoder, EncodeOptions, Encoder, FrameSink, FrameSource};
use puppetcat_project::model::AppliedFilter;
use puppetcat_render::{Compositor, CpuCompositor, Layer, Placement, plan_frame};
use serde::Deserialize;

/// What a flattened clip is. Typed, so a kind check the compiler has not
/// seen cannot exist - the document says "video"/"audio"/"image".
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClipKind {
    /// Footage: pictures over time, possibly with its own sound.
    Video,
    /// Sound only. Contributes to the mix and never to the picture.
    Audio,
    /// A still: a one-frame stream, decoded looping.
    Image,
    /// A treatment with no pixels of its own: its chain runs over everything
    /// composited beneath its track for its span, blended back by its
    /// opacity, ramped by its fades. See `composite_treated`.
    Layer,
}

impl ClipKind {
    /// True for the kinds that put pixels on screen.
    fn is_visual(self) -> bool {
        matches!(self, ClipKind::Video | ClipKind::Image)
    }
}

/// One clip, as the frontend's flattener describes it.
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExportClip {
    /// The media file this clip shows or plays.
    pub path: String,
    /// Whether the clip is footage, sound or a still.
    pub kind: ClipKind,
    /// Seconds into the timeline where the clip begins.
    pub start: f64,
    /// Seconds of timeline the clip covers.
    pub duration: f64,
    /// Seconds into the source where playback begins.
    pub source_start: f64,
    /// Which of the file's audio streams plays (n-th in file order); the
    /// file's default when absent.
    #[serde(default)]
    pub audio_track: Option<u32>,
    /// Index into the track stack, zero being bottom-most.
    pub track: usize,
    /// The track's picture is switched off.
    pub hidden: bool,
    /// The track's sound is switched off.
    pub muted: bool,
    /// Linear gain, 1 being unity.
    #[serde(default = "unity")]
    pub volume: f64,
    /// Audio fade up from the clip's start, in seconds.
    #[serde(default)]
    pub fade_in: f64,
    /// Audio fade out into the clip's end, in seconds.
    #[serde(default)]
    pub fade_out: f64,
    /// FFmpeg filter chain from the Filters tab, or empty.
    #[serde(default)]
    pub filter_chain: String,
    /// Playback rate. 1 is normal.
    #[serde(default = "unity")]
    pub speed: f64,
    /// False lets pitch rise with the rate, like tape.
    #[serde(default = "yes")]
    pub preserve_pitch: bool,
    /// Speed over the clip as `(at, speed)` points, `at` a fraction of the
    /// clip's length; empty for the constant `speed`. See `SpeedCurve`.
    #[serde(default)]
    pub speed_curve: Vec<(f64, f64)>,
    /// Played backwards.
    #[serde(default)]
    pub reverse: bool,
    /// Keys over the clip's placement and opacity, resolved by the UI from
    /// its animation presets. Empty for none.
    #[serde(default)]
    pub animation: Vec<ExportKey>,
    /// Mirrored left to right.
    #[serde(default)]
    pub flip_h: bool,
    /// Mirrored top to bottom.
    #[serde(default)]
    pub flip_v: bool,
    /// The blend mode's name; empty or "normal" is source-over.
    #[serde(default)]
    pub blend: String,
    /// Fractions cut off the source's left, top, right and bottom before it
    /// is fitted; absent for none.
    #[serde(default)]
    pub crop: Option<[f64; 4]>,
    /// The clip's applied effects, as the document holds them. When present
    /// they take precedence over `video_filter_chain`: the renderer builds
    /// the chain for its own backend from them, and runs the ones with
    /// shaders on the GPU.
    #[serde(default)]
    pub effects: Vec<AppliedFilter>,
    /// The fades transition resolution bakes in, kept apart from the effects
    /// so either can be rebuilt without the other.
    #[serde(skip)]
    pub transition_chain: String,
    /// Multiplier over the fitted size. 1 fills the frame, preserving aspect.
    #[serde(default = "unity")]
    pub scale: f64,
    /// Offset of the picture's centre from frame centre, frame-width fraction.
    #[serde(default)]
    pub offset_x: f64,
    /// Offset as a frame-height fraction.
    #[serde(default)]
    pub offset_y: f64,
    /// Clockwise rotation in degrees.
    #[serde(default)]
    pub rotation: f64,
    /// Blend strength over the layers beneath, 1 being solid. Defaulted for
    /// requests from a UI that predates it.
    #[serde(default = "unity")]
    pub opacity: f64,
    /// FFmpeg *video* filter chain from the Effects tab, or empty. Applied at
    /// decode, after scaling - see `DecodeOptions::filter_chain`.
    #[serde(default)]
    pub video_filter_chain: String,
    /// The transition into this clip's cut, when the UI put one there. The
    /// clip before it on the same track is found here, by adjacency - the UI
    /// only says what it wants, never how to overlap decoders.
    #[serde(default)]
    pub transition: Option<TransitionSpec>,
    /// Video opacity ramp up from the clip's start, in seconds. Set by
    /// transition resolution below, never by the UI directly.
    #[serde(default)]
    pub video_fade_in: f64,
    /// Video opacity ramp down into the clip's end, in seconds. Same source
    /// as `video_fade_in`.
    #[serde(default)]
    pub video_fade_out: f64,
    /// Seconds at the clip's end during which its last frame is held: how a
    /// transition keeps the outgoing picture on screen when its file has no
    /// more footage. Set by transition resolution, never by the UI.
    #[serde(skip)]
    pub hold_tail: f64,
    /// A motion transition arriving at the clip's start: what moves, and
    /// for how many seconds. Set by transition resolution, never by the UI.
    #[serde(skip)]
    pub motion_in: Option<(MotionKind, f64)>,
    /// A motion transition leaving at the clip's end; see `motion_in`.
    #[serde(skip)]
    pub motion_out: Option<(MotionKind, f64)>,
    /// The source's pixel width, when the UI knows it. What makes an
    /// aspect-correct decode possible - absent, the frame is filled edge to
    /// edge the way it always was.
    #[serde(default)]
    pub media_width: Option<u32>,
    /// The source's length in seconds, when the UI knows it - what says how
    /// much footage lies past the clip's out-point.
    #[serde(default)]
    pub media_duration: Option<f64>,
    /// The source's pixel height; see `media_width`.
    #[serde(default)]
    pub media_height: Option<u32>,
    /// Whether the file carries an audio stream, when the UI knows (the
    /// document records it at import). Absent falls back to probing, so an
    /// older caller still exports correctly - just slower to start.
    #[serde(default)]
    pub has_audio: Option<bool>,
}

/// One animation key, as the flattener hands it over.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExportKey {
    /// "scale", "offsetX", "offsetY", "rotation" or "opacity".
    pub property: String,
    /// Where in the clip, `0..=1`.
    pub at: f64,
    /// The value there, relative to the clip's own; see the engine's
    /// `animate` module.
    pub value: f64,
    /// "linear", "in", "out" or "inOut".
    #[serde(default)]
    pub ease: String,
}

/// A transition on the cut into a clip.
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TransitionSpec {
    /// "cross-fade", "fade-black", "fade-white", "wipe-left", "wipe-right",
    /// "push" or "zoom". Anything else is ignored.
    pub kind: String,
    /// Seconds the transition covers.
    pub duration: f64,
}

fn yes() -> bool {
    true
}

fn unity() -> f64 {
    1.0
}

/// A stretch of the timeline to export, in timeline seconds.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExportRange {
    /// Where the extract begins.
    pub start: f64,
    /// Where it ends.
    pub end: f64,
}

/// Everything a full export needs: the destination, the output format, and
/// the flattened clip list.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    /// The file to write. Siblings named `.{stem}.puppetcat-*` are used as
    /// scratch during the render and removed afterwards - unless
    /// `scratch_dir` names somewhere else, in which case the render happens
    /// entirely there and only the finished file crosses to `output`.
    pub output: String,
    /// Where to render before moving the finished file to `output`. `None`
    /// renders in place, the old behaviour. Set this to somewhere fast and
    /// local when `output` is slow or unreliable for a render's worth of
    /// sustained writing.
    #[serde(default)]
    pub scratch_dir: Option<String>,
    /// Output frame width in pixels.
    pub width: u32,
    /// Output frame height in pixels.
    pub height: u32,
    /// Frame rate numerator - an exact fraction, so 29.97 stays 30000/1001.
    pub rate_num: i64,
    /// Frame rate denominator; see `rate_num`.
    pub rate_den: i64,
    /// Constant rate factor. Lower is better quality and a bigger file.
    pub crf: u8,
    /// The x264 speed/size preset name, e.g. "medium".
    pub preset: String,
    /// The flattened clip list to render.
    pub clips: Vec<ExportClip>,
    /// Export only this stretch of the timeline. Everything is resolved as
    /// for the whole timeline first - transitions, fades, retimes - and the
    /// stretch is cut out of the result, so the file is an extract of the
    /// final edit, frame for frame. `None` is the whole timeline.
    #[serde(default)]
    pub range: Option<ExportRange>,
}

/// What the export loop calls to report and to ask "should I stop?".
pub struct Reporter<'a> {
    /// Called with (frame, total, stage).
    pub progress: &'a mut dyn FnMut(i64, i64, &'static str),
    /// Checked between frames and stages; true aborts cleanly.
    pub cancel: &'a AtomicBool,
}

impl Reporter<'_> {
    fn emit(&mut self, frame: i64, total: i64, stage: &'static str) {
        (self.progress)(frame, total, stage);
    }

    fn cancelled(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            Err("export cancelled".to_owned())
        } else {
            Ok(())
        }
    }
}

/// Turns per-cut transition requests into things the renderer already knows
/// how to draw: overlapping clips, opacity ramps, and fade filters.
///
/// Track indices are doubled first, so an incoming cross-fade clip gets an
/// odd lane of its own directly above the pair it dissolves over - stacking
/// against every other track is preserved, and nothing else occupies odd
/// lanes. Cuts are collected before anything mutates, so resolving one
/// transition cannot unhook the adjacency test of the next.
fn resolve_transitions(clips: &mut [ExportClip], rate: FrameRate, bake_fades: bool) {
    for clip in clips.iter_mut() {
        clip.track *= 2;
    }

    let fps = rate.fps().as_f64();
    let frame = 1.0 / fps;

    let mut cuts: Vec<Cut> = Vec::new();
    for (incoming, clip) in clips.iter().enumerate() {
        let Some(transition) = &clip.transition else {
            continue;
        };
        if clip.hidden || !clip.kind.is_visual() {
            continue;
        }
        // The outgoing clip is whatever ends where this one starts, on the
        // same lane. No match - the cut was edited apart - means the
        // transition is silently orphaned, exactly like the UI treats it.
        let outgoing = clips.iter().position(|other| {
            !other.hidden
                && other.kind.is_visual()
                && other.track == clip.track
                && (other.start + other.duration - clip.start).abs() < frame / 2.0
        });
        match outgoing {
            Some(outgoing) if outgoing != incoming => cuts.push(Cut {
                incoming,
                outgoing,
                kind: transition.kind.clone(),
                duration: transition.duration.max(0.0),
            }),
            _ => {}
        }
    }

    // In time order along the timeline, so by the time a clip is the outgoing
    // one its own lane is settled: the chain alternates from its first cut.
    cuts.sort_by(|a, b| clips[a.incoming].start.total_cmp(&clips[b.incoming].start));
    for cut in cuts {
        match cut.kind.as_str() {
            "cross-fade" => {
                match borrow_handle(clips, cut.outgoing, cut.incoming, cut.duration, frame) {
                    Handle::Overlap(d) => dissolve(clips, cut.outgoing, cut.incoming, d),
                    Handle::Short => {}
                    Handle::Missing => {
                        // The outgoing clip may still have footage past its
                        // out-point (or be a still, like the black of a
                        // fade): let it run on under the incoming clip's head
                        // for a true dissolve between the two pictures.
                        if let Some(d) =
                            extend_tail(clips, cut.outgoing, cut.incoming, cut.duration, frame)
                        {
                            dissolve(clips, cut.outgoing, cut.incoming, d);
                            continue;
                        }
                        // No handle to borrow without surfacing the cut: dip
                        // through black instead, using only footage each clip
                        // already shows - the outgoing clip's real tail
                        // opacity-ramping out, the incoming clip's real head
                        // ramping in. An opacity ramp, not a baked filter, so
                        // the paused monitor and the live scrub see the same
                        // dissolve the export does - nothing here needs FFmpeg
                        // to be running.
                        let Some(half) = dip_half(clips, &cut, frame) else {
                            continue;
                        };
                        clips[cut.outgoing].video_fade_out = half.min(clips[cut.outgoing].duration);
                        clips[cut.incoming].video_fade_in = half.min(clips[cut.incoming].duration);
                    }
                }
            }
            kind if MotionKind::parse(kind).is_some() => {
                let Some(motion) = MotionKind::parse(kind) else {
                    continue;
                };
                // A zoom is a dissolve with a scale on it; a wipe or a push
                // is all geometry, and shows both pictures at full strength.
                let dissolves = motion == MotionKind::Zoom;
                // Both pictures must be on screen at once. They can be when
                // the incoming clip has footage before its in-point (the
                // same media, continuous), or when the outgoing clip has
                // footage after its out-point. With neither, the cut is a
                // real edit and each clip moves through its own half over
                // black.
                let overlap =
                    match borrow_handle(clips, cut.outgoing, cut.incoming, cut.duration, frame) {
                        Handle::Overlap(d) => Some(d),
                        Handle::Short => continue,
                        Handle::Missing => {
                            extend_tail(clips, cut.outgoing, cut.incoming, cut.duration, frame)
                        }
                    };
                if let Some(d) = overlap {
                    clips[cut.outgoing].motion_out = Some((motion, d));
                    clips[cut.incoming].motion_in = Some((motion, d));
                    if dissolves {
                        dissolve(clips, cut.outgoing, cut.incoming, d);
                    }
                } else {
                    let Some(half) = dip_half(clips, &cut, frame) else {
                        continue;
                    };
                    {
                        let a = &mut clips[cut.outgoing];
                        a.motion_out = Some((motion, half.min(a.duration)));
                        if dissolves {
                            a.video_fade_out = half.min(a.duration);
                        }
                    }
                    {
                        let b = &mut clips[cut.incoming];
                        b.motion_in = Some((motion, half.min(b.duration)));
                        if dissolves {
                            b.video_fade_in = half.min(b.duration);
                        }
                    }
                }
            }
            "fade-black" | "fade-white" if bake_fades => {
                // Half the duration on each side of the cut, as fade filters
                // at decode. Frame-based, because the decoder emits exactly
                // one frame per output frame - so the fade lands on the same
                // frames the timeline arithmetic says it covers.
                let colour = if cut.kind == "fade-white" {
                    ":color=white"
                } else {
                    ""
                };
                let half = cut.duration / 2.0;
                {
                    let a = &mut clips[cut.outgoing];
                    let frames = ((half.min(a.duration) * fps).round() as i64).max(1);
                    let total = (a.duration * fps).round() as i64;
                    append_filter(
                        &mut a.transition_chain,
                        &format!(
                            "fade=t=out:start_frame={}:nb_frames={frames}{colour}",
                            (total - frames).max(0)
                        ),
                    );
                }
                {
                    let b = &mut clips[cut.incoming];
                    let frames = ((half.min(b.duration) * fps).round() as i64).max(1);
                    append_filter(
                        &mut b.transition_chain,
                        &format!("fade=t=in:start_frame=0:nb_frames={frames}{colour}"),
                    );
                }
            }
            // A kind this build does not know renders as a plain cut rather
            // than failing the export - the same degrade a missing effect
            // filter must NOT get, because there the user styled the picture.
            _ => {}
        }
    }
}

/// Dissolves the overlap of a transition: fades whichever of the two clips is
/// drawn on top. The incoming clip fades in when it is the upper one; when
/// the lanes alternate along a chain of transitions and it is the lower one,
/// the outgoing clip fades out over it instead - fading the lower clip in
/// would do nothing, hidden beneath a clip that is still opaque.
fn dissolve(clips: &mut [ExportClip], outgoing: usize, incoming: usize, d: f64) {
    if clips[incoming].track > clips[outgoing].track {
        clips[incoming].video_fade_in = d;
    } else {
        clips[outgoing].video_fade_out = d;
    }
}

/// The other lane of the pair a clip's lane belongs to. Lanes are doubled
/// before transitions resolve, so every original lane `2k` has a free lane
/// `2k + 1` beside it: the incoming clip of a transition goes to whichever of
/// the two its outgoing clip is not on. In a chain of transitions that
/// alternates - A on `2k`, B on `2k + 1`, C back on `2k` - so the outgoing
/// clip, running on under the incoming one's head, never shares a lane with
/// it, and no two clips of the chain ever do. (The compositor draws one clip
/// per lane at a time, so a shared lane would hide one picture of the
/// transition and fade the other in alone over black.)
fn other_lane(track: usize) -> usize {
    track ^ 1
}

/// What borrowing a handle for a transition came to.
enum Handle {
    /// The incoming clip now starts this many seconds early, on the lane
    /// above, overlapping the outgoing one's tail.
    Overlap(f64),
    /// There is a handle but too little of it to span a frame.
    Short,
    /// No handle: the cut is a real edit, and there is nothing to borrow.
    Missing,
}

/// Extends the incoming clip backwards over the outgoing one's tail, when
/// that reveals nothing the timeline is not already showing.
///
/// Borrowing a handle - source the incoming clip has *before* its in-point -
/// is only honest when that source is already covered by the outgoing clip:
/// the same media, with nothing missing between where it leaves off and where
/// the incoming clip picks up. Then the transition reveals nothing the
/// timeline isn't already showing (touching exactly, or even overlapping, is
/// fine - only a real gap is not). A still has no such concept - the same
/// frame is available regardless - so it always qualifies. The moment there's
/// an actual cut between them (a gap in source time, or different media
/// entirely), the "handle" would be exactly the footage that edit removed, so
/// there is none to borrow.
fn borrow_handle(
    clips: &mut [ExportClip],
    outgoing: usize,
    incoming: usize,
    duration: f64,
    frame: f64,
) -> Handle {
    let (a_track, a_duration, a_path, a_source_end) = {
        let a = &clips[outgoing];
        (
            a.track,
            a.duration,
            a.path.clone(),
            a.source_start + a.duration * a.speed,
        )
    };
    let b = &mut clips[incoming];
    let has_handle = b.kind == ClipKind::Image
        || (a_path == b.path && b.source_start - a_source_end < frame / 2.0);
    if !has_handle {
        return Handle::Missing;
    }
    // No handle, shorter transition: the duration clamps to what actually
    // exists rather than freezing or inventing frames.
    let mut d = duration.min(a_duration).min(b.duration);
    if b.kind != ClipKind::Image {
        d = d.min(b.source_start / b.speed.max(0.0625));
    }
    if d < frame {
        return Handle::Short;
    }
    b.start -= d;
    b.duration += d;
    if b.kind != ClipKind::Image {
        b.source_start -= d * b.speed;
    }
    // Sound rides the picture: the pre-roll fades in rather than arriving at
    // full level a transition early.
    b.fade_in = b.fade_in.max(d);
    b.track = other_lane(a_track);
    Handle::Overlap(d)
}

/// Lets the outgoing clip run on past its out-point under the head of the
/// incoming one, so a transition between two different clips shows both
/// pictures instead of dipping through black.
///
/// What it shows there is whatever the file still has after the out-point; a
/// still has all it needs; and where the file has run out - a clip used right
/// to its end, which is most of them - the last frame is held. The incoming
/// clip moves to the lane above, keeping its own timing, and the outgoing
/// one's sound fades out across the overlap. Returns the overlap's length, or
/// `None` when it would be under a frame.
fn extend_tail(
    clips: &mut [ExportClip],
    outgoing: usize,
    incoming: usize,
    duration: f64,
    frame: f64,
) -> Option<f64> {
    let b_duration = clips[incoming].duration;
    let a = &mut clips[outgoing];
    let d = duration.min(b_duration).min(a.duration);
    if d < frame {
        return None;
    }
    // How much of the overlap real footage covers; the rest is held.
    let real = if a.kind == ClipKind::Image {
        d
    } else if a.reverse || !a.speed_curve.is_empty() {
        0.0
    } else {
        let source_end = a.source_start + a.duration * a.speed;
        a.media_duration
            .map_or(0.0, |length| (length - source_end) / a.speed.max(0.0625))
            .clamp(0.0, d)
    };
    a.duration += d;
    a.hold_tail = d - real;
    a.fade_out = a.fade_out.max(d);
    clips[incoming].track = other_lane(a.track);
    Some(d)
}

/// Half the span each clip gets when a transition dips instead of
/// overlapping, or `None` when that is under a frame.
fn dip_half(clips: &[ExportClip], cut: &Cut, frame: f64) -> Option<f64> {
    let half = cut
        .duration
        .min(clips[cut.outgoing].duration)
        .min(clips[cut.incoming].duration)
        / 2.0;
    (half >= frame).then_some(half)
}

/// One cut with a transition on it, found before anything is mutated.
struct Cut {
    incoming: usize,
    outgoing: usize,
    kind: String,
    duration: f64,
}

/// Appends one filter to a chain, comma-separated. Effects the user stacked
/// come first; a transition fades the styled picture, not the raw one.
fn append_filter(chain: &mut String, filter: &str) {
    if !chain.is_empty() {
        chain.push(',');
    }
    chain.push_str(filter);
}

/// Renders `request` and returns the path written.
pub fn render(request: &ExportRequest, mut reporter: Reporter<'_>) -> Result<String, String> {
    if request.clips.is_empty() {
        return Err("there is nothing on the timeline to export".to_owned());
    }

    let rate = FrameRate::new(Rational::new(request.rate_num, request.rate_den));
    let output = PathBuf::from(&request.output);

    // Transitions become overlaps, ramps and fade filters before anything
    // else reads the clip list, so the picture and sound paths below never
    // know transitions exist.
    let mut resolved = request.clips.clone();
    resolve_transitions(&mut resolved, rate, true);

    // Stills composite exactly like footage; they only differ in how they are
    // decoded, which is handled where the decoder is opened.
    let visible: Vec<&ExportClip> = resolved
        .iter()
        .filter(|clip| (clip.kind.is_visual() || clip.kind == ClipKind::Layer) && !clip.hidden)
        .collect();
    let audible: Vec<&ExportClip> = resolved
        .iter()
        .filter(|clip| clip.kind == ClipKind::Audio && !clip.muted)
        .collect();

    // A video clip carries its own sound, so an unmuted video track
    // contributes to the mix as well as to the picture.
    let mut sound: Vec<&ExportClip> = audible;
    sound.extend(
        resolved
            .iter()
            .filter(|clip| clip.kind == ClipKind::Video && !clip.muted),
    );

    // An unmuted clip can still have no audio stream - a screen recording, a
    // silent render. FFmpeg refuses a filtergraph that names `[N:a]` on such
    // an input rather than treating it as silence, so membership in the mix
    // needs the file's truth. The document learnt it at import and the UI
    // sends it along; a request that omits it falls back to probing, once
    // per unique path.
    let mut probed: HashMap<&str, bool> = HashMap::new();
    sound.retain(|clip| {
        clip.has_audio.unwrap_or_else(|| {
            *probed.entry(clip.path.as_str()).or_insert_with(|| {
                puppetcat_media::probe(&clip.path).is_ok_and(|info| info.audio.is_some())
            })
        })
    });

    let full_end = resolved
        .iter()
        .map(|clip| clip.start + clip.duration)
        .fold(0.0f64, f64::max);
    let full_frames = (full_end * rate.fps().as_f64()).round() as i64;
    if full_frames <= 0 {
        return Err("the timeline is empty".to_owned());
    }
    // The frames of the timeline that become the file: all of them, or the
    // requested stretch snapped to the frame grid and kept inside the edit.
    let (first_frame, end_frame) = frame_span(request.range, rate, full_frames)?;
    let total_frames = end_frame - first_frame;
    // The mix is built to `timeline_end` and has `skip` cut off its head.
    let timeline_end = rate.time_of_frame(end_frame).as_f64();
    let skip = rate.time_of_frame(first_frame).as_f64();

    // Render into siblings of the output so the move at the end stays on one
    // filesystem, then clean up whatever we made - unless `scratch_dir`
    // names somewhere else, in which case everything below renders there
    // instead, and only the finished file crosses to `output`, as a final
    // explicit step.
    let stem = output
        .file_stem()
        .map_or_else(|| "puppetcat".into(), |s| s.to_string_lossy());
    let scratching = request.scratch_dir.is_some();
    let directory: PathBuf = match &request.scratch_dir {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            std::fs::create_dir_all(&dir).map_err(|error| {
                format!(
                    "could not create the scratch folder {}: {error}",
                    dir.display()
                )
            })?;
            dir
        }
        None => output.parent().unwrap_or(Path::new(".")).to_path_buf(),
    };
    let silent = directory.join(format!(".{stem}.puppetcat-video.mp4"));
    let mixed = directory.join(format!(".{stem}.puppetcat-audio.m4a"));
    // Where the finished render lands before crossing to `output` - `output`
    // itself when there is no separate scratch folder, so that case does
    // exactly what it always did: one write, no extra move.
    let render_target = if scratching {
        directory.join(format!(".{stem}.puppetcat-final.mp4"))
    } else {
        output.clone()
    };

    let result = (|| -> Result<(), String> {
        render_picture(
            request,
            rate,
            total_frames,
            &visible,
            first_frame,
            &silent,
            &mut reporter,
        )?;

        if sound.is_empty() {
            std::fs::rename(&silent, &render_target)
                .map_err(|error| format!("could not write {}: {error}", render_target.display()))?;
        } else {
            reporter.cancelled()?;
            reporter.emit(0, total_frames, "mixing audio");
            let mix: Vec<AudioClip> = sound.iter().flat_map(|clip| audio_pieces(clip)).collect();
            audio::mix_to_file_from(&mix, timeline_end, skip, &mixed)
                .map_err(|error| error.to_string())?;
            verify_mixed_duration(&mixed, timeline_end - skip)?;

            reporter.cancelled()?;
            reporter.emit(total_frames, total_frames, "muxing");
            audio::mux(&silent, &mixed, &render_target).map_err(|error| error.to_string())?;
        }

        if scratching {
            reporter.cancelled()?;
            reporter.emit(total_frames, total_frames, "moving to destination");
            move_finished_file(&render_target, &output)?;
        }
        Ok(())
    })();

    let _ = std::fs::remove_file(&silent);
    let _ = std::fs::remove_file(&mixed);
    if scratching {
        // Left behind only if the move above failed - a successful move has
        // already taken it to `output`, so there is nothing here to clean.
        let _ = std::fs::remove_file(&render_target);
    }

    result.map(|()| output.to_string_lossy().into_owned())
}

/// The frames `[first, end)` of a `full_frames`-long timeline that a request
/// asks for. No range is all of them; a range is snapped to the frame grid
/// and clamped to the edit, and one that leaves nothing is an error rather
/// than an empty file.
fn frame_span(
    range: Option<ExportRange>,
    rate: FrameRate,
    full_frames: i64,
) -> Result<(i64, i64), String> {
    let Some(range) = range else {
        return Ok((0, full_frames));
    };
    if !range.start.is_finite() || !range.end.is_finite() {
        return Err("the export range is not a valid time".to_owned());
    }
    let fps = rate.fps().as_f64();
    let first = ((range.start * fps).round() as i64).clamp(0, full_frames);
    let end = ((range.end * fps).round() as i64).clamp(0, full_frames);
    if end <= first {
        return Err(format!(
            "the export range {:.2}s to {:.2}s holds no part of the timeline",
            range.start, range.end
        ));
    }
    Ok((first, end))
}

/// Moves a finished render from the scratch folder to where the user
/// actually asked for it. A plain rename first, since that is instant when
/// scratch and destination share a filesystem; falling back to copying the
/// whole file and then deleting the original is what makes a scratch folder
/// on a *different* volume than the destination work at all - `rename(2)`
/// refuses that outright (`EXDEV`) rather than doing the copy itself.
fn move_finished_file(from: &Path, to: &Path) -> Result<(), String> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)
        .map_err(|error| format!("could not write {}: {error}", to.display()))?;
    std::fs::remove_file(from).map_err(|error| {
        format!(
            "wrote {} but could not remove the scratch copy at {}: {error}",
            to.display(),
            from.display()
        )
    })
}

/// The mixed-audio file's own filter graph pads and trims itself to exactly
/// `timeline_end` (see `apad=whole_dur` in `mix_graph`), so a shorter result
/// here means the encode was physically cut off after the graph already
/// decided to produce the full length - almost always a write failure (a
/// full disk, most often) that the encoder or muxer didn't surface as an
/// error. This has shipped silently before: catch it here rather than hand
/// back a file whose sound quietly stops partway through.
fn verify_mixed_duration(mixed: &Path, timeline_end: f64) -> Result<(), String> {
    let mixed_seconds = puppetcat_media::probe(mixed)
        .ok()
        .and_then(|info| info.duration)
        .map_or(0.0, |duration| duration.as_f64());
    if mixed_seconds + 1.0 < timeline_end {
        return Err(format!(
            "the mixed audio came out to {mixed_seconds:.1}s but the timeline is \
             {timeline_end:.1}s long - the encode was likely cut short by a write \
             failure (check available disk space) rather than finishing cleanly"
        ));
    }
    Ok(())
}

/// The engine's view of one audible clip - or several, when its speed
/// changes over it. Sound can only change tempo in steps, so a curve is cut
/// into pieces of constant rate, each at the mean of its stretch of the
/// curve and starting where the curve says the source had got to. A reverse
/// runs the pieces' sound backwards, and the pieces themselves in reverse
/// order of source, which is what playing the clip backwards means.
pub fn audio_pieces(clip: &ExportClip) -> Vec<AudioClip> {
    let mut chain = clip.filter_chain.clone();
    if clip.reverse {
        chain = if chain.is_empty() {
            "areverse".to_owned()
        } else {
            format!("areverse,{chain}")
        };
    }
    let Some(curve) = SpeedCurve::new(&clip.speed_curve) else {
        return vec![AudioClip {
            path: PathBuf::from(&clip.path),
            track: clip.audio_track,
            start: clip.start,
            duration: clip.duration,
            source_start: clip.source_start,
            speed: audio::clamp_speed(clip.speed),
            preserve_pitch: clip.preserve_pitch,
            volume: clip.volume,
            fade_in: clip.fade_in,
            fade_out: clip.fade_out,
            filter_chain: chain,
        }];
    };
    // Pieces a tenth of a second long, or eight at least: fine enough that
    // a tempo step is not heard, coarse enough that the graph stays small.
    let count = ((clip.duration / 0.1).ceil() as usize).clamp(8, 400);
    let span = curve.mean() * clip.duration;
    curve
        .pieces(count)
        .into_iter()
        .map(|(x0, x1, consumed, mean)| {
            let piece_duration = (x1 - x0) * clip.duration;
            let forward = consumed * clip.duration;
            let source_start = if clip.reverse {
                // Backwards: this piece plays the source that ends where the
                // forward map had got to, so it starts one piece earlier.
                clip.source_start + (span - forward - mean * piece_duration).max(0.0)
            } else {
                clip.source_start + forward
            };
            let piece_start = clip.start + x0 * clip.duration;
            let piece_end = piece_start + piece_duration;
            // The clip's fades, as they fall on this piece.
            let fade_in = (clip.fade_in - x0 * clip.duration).clamp(0.0, piece_duration);
            let fade_out_from = clip.start + clip.duration - clip.fade_out;
            let fade_out = (piece_end - fade_out_from.max(piece_start)).clamp(0.0, piece_duration);
            AudioClip {
                path: PathBuf::from(&clip.path),
                track: clip.audio_track,
                start: piece_start,
                duration: piece_duration,
                source_start,
                speed: audio::clamp_speed(mean),
                preserve_pitch: clip.preserve_pitch,
                volume: clip.volume,
                fade_in: if clip.fade_in > 0.0 { fade_in } else { 0.0 },
                fade_out: if clip.fade_out > 0.0 { fade_out } else { 0.0 },
                filter_chain: chain.clone(),
            }
        })
        .collect()
}

/// One decoded picture on its way to the compositor, with everything the
/// layer it becomes needs. Generic over how the frame is held: owned in the
/// export, shared out of the reader pool in the monitor.
struct Source<F> {
    frame: F,
    opacity: f32,
    transform: Transform,
    track: usize,
    blend: puppetcat_core::timeline::Blend,
    passes: Vec<ShaderPass>,
}

/// Hides every column of `frame` that a motion transition's wipe has not
/// uncovered. `reveal` is the visible stretch of the *output* frame's width as
/// `(left, right)` fractions; the picture sits centred in that frame, so its
/// own columns are found by shifting. Hidden columns become transparent,
/// which both compositors already draw as nothing, so a wipe needs no
/// compositor of its own. It is measured against the fitted picture, before
/// the clip's own scale and offset - a clip with its own placement wipes
/// along the frame's axis only approximately.
fn revealed(mut frame: Frame, reveal: Option<(f64, f64)>, output_width: u32) -> Frame {
    let Some((left, right)) = reveal else {
        return frame;
    };
    let width = frame.width() as usize;
    let origin = (f64::from(output_width) - width as f64) / 2.0;
    let column = |fraction: f64| {
        (fraction * f64::from(output_width) - origin)
            .round()
            .clamp(0.0, width as f64) as usize
    };
    let from = column(left);
    let to = column(right);
    let to = to.max(from);
    for row in frame.pixels_mut().chunks_exact_mut(width * 4) {
        row[..from * 4].fill(0);
        row[to * 4..].fill(0);
    }
    frame
}

/// The fraction-to-pixel placement of one composited layer: fitted and
/// centred is the base, the clip's transform moves it from there. The one
/// definition the exporter and the preview share - these two paths must
/// never place a picture differently, or the paused truth lies about the
/// file.
fn place_layer<'a>(
    frame: &'a Frame,
    opacity: f32,
    transform: &Transform,
    width: u32,
    height: u32,
) -> Layer<'a> {
    let x = (i64::from(width) - i64::from(frame.width())) / 2;
    let y = (i64::from(height) - i64::from(frame.height())) / 2;
    let placement = if transform.is_identity() {
        Placement::IDENTITY
    } else {
        Placement {
            scale: transform.scale as f32,
            rotation: transform.rotation.to_radians() as f32,
            translate_x: (transform.offset_x * f64::from(width)) as f32,
            translate_y: (transform.offset_y * f64::from(height)) as f32,
        }
    };
    Layer::new(frame)
        .at(x as i32, y as i32)
        .with_opacity(opacity)
        .with_placement(placement)
}

/// The best compositor this machine offers: the GPU when the `gpu` feature is
/// on and the machine has one, the CPU reference otherwise. Never an error -
/// a machine with no adapter renders slower, not not-at-all.
fn best_compositor() -> (Box<dyn Compositor + Send>, bool) {
    #[cfg(feature = "gpu")]
    if let Some(gpu) = puppetcat_render::WgpuCompositor::new() {
        return (Box::new(gpu), true);
    }
    (Box::new(CpuCompositor), false)
}

/// Composites every frame of the timeline into a soundless video file.
fn render_picture(
    request: &ExportRequest,
    rate: FrameRate,
    total_frames: i64,
    visible: &[&ExportClip],
    first_frame: i64,
    destination: &Path,
    reporter: &mut Reporter<'_>,
) -> Result<(), String> {
    let (mut compositor, gpu) = best_compositor();
    let BuiltTimeline {
        timeline,
        stills,
        decode_sizes,
        filter_chains,
        tracks,
        treatments,
        pre_chains,
        passes,
        origins,
    } = build_timeline(request, rate, visible, gpu);

    let mut encoder = Encoder::create(
        destination,
        request.width,
        request.height,
        rate,
        &EncodeOptions {
            crf: request.crf,
            preset: request.preset.clone(),
            ..EncodeOptions::default()
        },
    )
    .map_err(|error| error.to_string())?;

    // One decoder per clip, opened at its in-point the first time the clip is
    // needed and dropped the moment it leaves the playhead. Every decoder is
    // opened at `output rate / clip speed`, so pulling exactly one frame per
    // output frame keeps each of them in step with the plan's source times
    // without any seeking - including retimed clips.
    let mut decoders: HashMap<ClipId, Decoder> = HashMap::new();
    // A clip whose speed changes, or runs backwards, cannot be followed by a
    // paced decoder: each of its frames is sought by its own source time,
    // through a pool that keeps the reader rolling where it can.
    let sought = puppetcat_media::ReaderPool::with_defaults();

    for index in first_frame..first_frame + total_frames {
        reporter.cancelled()?;

        let time = rate.time_of_frame(index);
        let plan = plan_frame(&timeline, time);

        let mut sources: Vec<Source<Frame>> = Vec::with_capacity(plan.layers.len());
        for layer in &plan.layers {
            if !layer.paced {
                let (decode_width, decode_height) = decode_sizes
                    .get(&layer.clip)
                    .copied()
                    .unwrap_or((request.width, request.height));
                let chain = filter_chains.get(&layer.clip).map(String::as_str);
                let pre = pre_chains.get(&layer.clip).map(String::as_str);
                if let Ok(frame) = sought.frame_at(
                    &layer.media,
                    layer.source_time,
                    decode_width,
                    decode_height,
                    stills.contains(&layer.clip),
                    chain,
                    pre,
                ) {
                    sources.push(Source {
                        frame: revealed(frame.as_ref().clone(), layer.reveal, request.width),
                        opacity: layer.opacity,
                        transform: layer.transform,
                        track: tracks.get(&layer.clip).copied().unwrap_or(0),
                        blend: layer.blend,
                        passes: passes.get(&layer.clip).cloned().unwrap_or_default(),
                    });
                }
                continue;
            }
            let decoder = match decoders.entry(layer.clip) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    // Aspect-correct: decode at the source's fitted size and
                    // let the compositor place it, rather than stretching to
                    // the frame and losing the picture's shape.
                    let (decode_width, decode_height) = decode_sizes
                        .get(&layer.clip)
                        .copied()
                        .unwrap_or((request.width, request.height));

                    // A retimed clip advances the source by `speed / fps`
                    // seconds per output frame, so the decoder must emit
                    // frames exactly that far apart: a rate of `fps / speed`.
                    // (At 2x, 300 output frames cover 20s of source - the
                    // decoder emits 15 frames per source second, not 60.)
                    let decode_rate = if layer.speed == Rational::ONE {
                        rate
                    } else {
                        FrameRate::new(rate.fps() / layer.speed)
                    };

                    // A decoder opened partway into its clip (an extract
                    // beginning inside it) still starts at the clip's own
                    // in-point and discards the frames before now: the
                    // frame-counted filters it carries - a baked fade -
                    // count from the clip's first frame, not from here.
                    let (open_at, skip) = match origins.get(&layer.clip) {
                        Some(&(start, source_start)) if time > start => (
                            source_start,
                            ((time - start).as_f64() * rate.fps().as_f64()).round() as i64,
                        ),
                        _ => (layer.source_time, 0),
                    };
                    let mut options = DecodeOptions::default()
                        .starting_at(open_at)
                        .scaled_to(decode_width, decode_height)
                        .at_rate(decode_rate);

                    // Effects and transition fades, as one FFmpeg chain. The
                    // decoder guards the frame size after it, so an effect
                    // that resizes cannot shear the pipe.
                    if let Some(chain) = filter_chains.get(&layer.clip) {
                        options = options.filtered(chain.clone());
                    }
                    if let Some(pre) = pre_chains.get(&layer.clip) {
                        options = options.prefiltered(pre.clone());
                    }

                    // A still is a one-frame stream. Without looping it would
                    // contribute a single frame and then disappear.
                    if stills.contains(&layer.clip) {
                        options = options.repeating().starting_at(Rational::ZERO);
                    }

                    let mut opened =
                        Decoder::open(&layer.media, &options).map_err(|error| error.to_string())?;
                    for _ in 0..skip {
                        if opened
                            .next_frame()
                            .map_err(|error| error.to_string())?
                            .is_none()
                        {
                            break;
                        }
                    }
                    entry.insert(opened)
                }
            };

            // A source that has run out contributes nothing rather than
            // aborting the export - a clip trimmed past its media's end is a
            // mistake in the edit, not a failure of the renderer.
            if let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? {
                sources.push(Source {
                    frame: revealed(frame, layer.reveal, request.width),
                    opacity: layer.opacity,
                    transform: layer.transform,
                    track: tracks.get(&layer.clip).copied().unwrap_or(0),
                    blend: layer.blend,
                    passes: passes.get(&layer.clip).cloned().unwrap_or_default(),
                });
            }
        }

        let seconds = time.as_f64() as f32;
        let layers: Vec<(Layer<'_>, usize)> = sources
            .iter()
            .map(|source| {
                (
                    place_layer(
                        &source.frame,
                        source.opacity,
                        &source.transform,
                        request.width,
                        request.height,
                    )
                    .with_blend(source.blend)
                    .with_passes(&source.passes)
                    .at_time(seconds),
                    source.track,
                )
            })
            .collect();

        let composed = composite_treated(
            &mut *compositor,
            request.width,
            request.height,
            time,
            &layers,
            &treatments,
        );
        encoder
            .write_frame(&composed)
            .map_err(|error| error.to_string())?;

        // Retire decoders whose clip has finished, so a long timeline does not
        // hold an ffmpeg process open for every clip it has ever passed.
        let live: Vec<ClipId> = plan.layers.iter().map(|layer| layer.clip).collect();
        decoders.retain(|clip, _| live.contains(clip));

        if index % 15 == 0 {
            reporter.emit(index - first_frame, total_frames, "rendering");
        }
    }

    encoder.finish().map_err(|error| error.to_string())
}

/// An engine timeline plus the per-clip facts the decoders need that the
/// engine's model has no field for.
struct BuiltTimeline {
    timeline: Timeline,
    /// Clips that are stills: one-frame streams, decoded looping.
    stills: std::collections::HashSet<ClipId>,
    /// Contain-fitted decode size per clip, where the source's size is known.
    decode_sizes: HashMap<ClipId, (u32, u32)>,
    /// The clip's effect chain, where it has one.
    filter_chains: HashMap<ClipId, String>,
    /// Each picture's track, so a treatment knows what lies beneath it.
    tracks: HashMap<ClipId, usize>,
    /// The clip's pre-fit chain - its crop - where it has one.
    pre_chains: HashMap<ClipId, String>,
    /// The clip's shader passes, on a GPU renderer.
    passes: HashMap<ClipId, Vec<ShaderPass>>,
    /// The layers: treatments over the stack, by span.
    treatments: Vec<Treatment>,
    /// Each picture clip's start on the timeline and in-point in its media.
    origins: HashMap<ClipId, (Rational, Rational)>,
}

/// A layer clip, as the compositor needs it: when, over which tracks, what
/// chain, and how hard.
#[derive(Clone, Debug)]
struct Treatment {
    start: Rational,
    end: Rational,
    track: usize,
    chain: String,
    /// The layer's shader passes, when the renderer runs them; the chain is
    /// then whatever the GPU cannot.
    passes: Vec<ShaderPass>,
    strength: f32,
    ramp_in: f64,
    ramp_out: f64,
}

impl Treatment {
    fn covers(&self, time: Rational) -> bool {
        self.start <= time && time < self.end
    }

    /// How hard the treatment is applied at `time`: the strength, eased in
    /// and out over the ramps at either end.
    fn strength_at(&self, time: Rational) -> f32 {
        let at = time.as_f64() - self.start.as_f64();
        let left = self.end.as_f64() - time.as_f64();
        let mut ramp = 1.0_f64;
        if self.ramp_in > 0.0 && at < self.ramp_in {
            ramp = ramp.min(at / self.ramp_in);
        }
        if self.ramp_out > 0.0 && left < self.ramp_out {
            ramp = ramp.min(left / self.ramp_out);
        }
        (f64::from(self.strength) * ramp.clamp(0.0, 1.0)) as f32
    }
}

/// `a` towards `b` by `amount`, per channel.
fn mix(a: &Frame, b: &Frame, amount: f32) -> Frame {
    let amount = amount.clamp(0.0, 1.0);
    let mut out = a.clone();
    for (pixel, over) in out.pixels_mut().iter_mut().zip(b.pixels().iter()) {
        let base = f32::from(*pixel);
        *pixel = (base + (f32::from(*over) - base) * amount).round() as u8;
    }
    out
}

/// Composites `sources` - each placed layer with the track it came from,
/// bottom-most first - with every treatment live at `time` applied to the
/// stack beneath its track. Without a live treatment this is one composite;
/// with one, the stack is drawn up to the treatment's track, run through its
/// chain, blended back by its strength, and used as the ground for the rest.
fn composite_treated(
    compositor: &mut dyn Compositor,
    width: u32,
    height: u32,
    time: Rational,
    sources: &[(Layer<'_>, usize)],
    treatments: &[Treatment],
) -> Frame {
    let mut live: Vec<&Treatment> = treatments
        .iter()
        .filter(|treatment| treatment.covers(time))
        .collect();
    if live.is_empty() {
        let layers: Vec<Layer<'_>> = sources.iter().map(|(layer, _)| *layer).collect();
        return compositor.composite(width, height, &layers);
    }
    live.sort_by_key(|treatment| treatment.track);

    let mut ground: Option<Frame> = None;
    let mut next = 0;
    for treatment in live {
        let below = {
            let mut layers: Vec<Layer<'_>> = ground.as_ref().map(Layer::new).into_iter().collect();
            while next < sources.len() && sources[next].1 < treatment.track {
                layers.push(sources[next].0);
                next += 1;
            }
            compositor.composite(width, height, &layers)
        };
        let strength = treatment.strength_at(time);
        let treated = if strength <= 0.0 {
            below
        } else {
            // Shader passes run through the compositor over the ground as a
            // layer of its own; whatever is left for FFmpeg runs after.
            let shaded = if treatment.passes.is_empty() {
                below.clone()
            } else {
                let ground = [Layer::new(&below)
                    .with_passes(&treatment.passes)
                    .at_time(time.as_f64() as f32)];
                compositor.composite(width, height, &ground)
            };
            let result = if treatment.chain.is_empty() {
                Ok(shaded)
            } else {
                puppetcat_media::treat(&shaded, &treatment.chain)
            };
            match result {
                Ok(treated) if strength >= 1.0 => treated,
                Ok(treated) => mix(&below, &treated, strength),
                // A chain FFmpeg refuses leaves the picture as it was
                // rather than blanking it; the export says nothing because
                // the catalogue validated every template at load.
                Err(_) => below,
            }
        };
        ground = Some(treated);
    }
    let mut layers: Vec<Layer<'_>> = ground.as_ref().map(Layer::new).into_iter().collect();
    layers.extend(sources[next..].iter().map(|(layer, _)| *layer));
    compositor.composite(width, height, &layers)
}

/// Converts the flattened clip list into an engine timeline.
fn build_timeline(
    request: &ExportRequest,
    rate: FrameRate,
    visible: &[&ExportClip],
    gpu: bool,
) -> BuiltTimeline {
    let mut timeline = Timeline::new(request.width, request.height, rate);
    let mut stills = std::collections::HashSet::new();
    let mut decode_sizes: HashMap<ClipId, (u32, u32)> = HashMap::new();
    let mut filter_chains: HashMap<ClipId, String> = HashMap::new();
    let mut tracks_of: HashMap<ClipId, usize> = HashMap::new();
    let mut treatments: Vec<Treatment> = Vec::new();
    let mut pre_chains: HashMap<ClipId, String> = HashMap::new();
    let mut passes: HashMap<ClipId, Vec<ShaderPass>> = HashMap::new();
    let mut origins: HashMap<ClipId, (Rational, Rational)> = HashMap::new();

    let lanes = visible.iter().map(|clip| clip.track).max().unwrap_or(0) + 1;
    let tracks: Vec<_> = (0..lanes)
        .map(|index| timeline.add_track(Track::new(format!("T{index}"), TrackKind::Video)))
        .collect();

    for clip in visible {
        // Quantise to the frame grid on the way in. The UI works in f64
        // seconds; the engine works in exact rationals, and this is the seam
        // where a value stops being approximate.
        let start = quantise(clip.start, rate);
        let duration = quantise(clip.duration, rate);
        if duration.is_zero() {
            continue;
        }

        // A layer has no pixels to decode: it is a treatment over the
        // stack, kept beside the timeline rather than in it.
        if clip.kind == ClipKind::Layer {
            let chain = full_chain(clip, gpu);
            let layer_passes = if gpu { shader_passes(clip) } else { Vec::new() };
            if !chain.is_empty() || !layer_passes.is_empty() {
                treatments.push(Treatment {
                    start,
                    end: start + duration,
                    track: clip.track,
                    chain,
                    passes: layer_passes,
                    strength: clip.opacity.clamp(0.0, 1.0) as f32,
                    ramp_in: clip.fade_in.max(0.0),
                    ramp_out: clip.fade_out.max(0.0),
                });
            }
            continue;
        }

        let mut engine_clip = Clip::new(MediaRef::new(&clip.path), start, duration);
        engine_clip.source_start = quantise(clip.source_start, rate);
        // The same clamp the audio path applies, so a 2x clip means the same
        // thing to picture and sound. A still has no meaningful rate.
        if clip.kind != ClipKind::Image {
            engine_clip.speed =
                Rational::approximate(audio::clamp_speed(clip.speed)).unwrap_or(Rational::ONE);
            engine_clip.retime = SpeedCurve::new(&clip.speed_curve);
            engine_clip.reverse = clip.reverse;
        }
        engine_clip.animation = animation_of(&clip.animation);
        engine_clip.blend = puppetcat_core::timeline::Blend::parse(&clip.blend);
        engine_clip.transform = Transform {
            scale: clip.scale,
            offset_x: clip.offset_x,
            offset_y: clip.offset_y,
            rotation: clip.rotation,
        };
        engine_clip.opacity = clip.opacity.clamp(0.0, 1.0) as f32;
        // Quantised like every other time: the ramp must land on the same
        // frame grid the overlap does, or the dissolve ends a frame early.
        engine_clip.video_fade_in = quantise(clip.video_fade_in, rate);
        engine_clip.video_fade_out = quantise(clip.video_fade_out, rate);
        engine_clip.hold_tail = quantise(clip.hold_tail, rate);
        engine_clip.motion_in = clip.motion_in.map(|(kind, span)| Motion {
            kind,
            span: quantise(span, rate),
        });
        engine_clip.motion_out = clip.motion_out.map(|(kind, span)| Motion {
            kind,
            span: quantise(span, rate),
        });

        if let Some(id) = timeline.add_clip(tracks[clip.track], engine_clip) {
            tracks_of.insert(id, clip.track);
            origins.insert(id, (start, quantise(clip.source_start, rate)));
            if clip.kind == ClipKind::Image {
                stills.insert(id);
            }
            if let Some(size) = fitted_size(request, clip) {
                decode_sizes.insert(id, size);
            }
            let chain = full_chain(clip, gpu);
            if !chain.is_empty() {
                filter_chains.insert(id, chain);
            }
            let pre = pre_chain(clip);
            if !pre.is_empty() {
                pre_chains.insert(id, pre);
            }
            if gpu {
                let clip_passes = shader_passes(clip);
                if !clip_passes.is_empty() {
                    passes.insert(id, clip_passes);
                }
            }
        }
    }

    BuiltTimeline {
        timeline,
        stills,
        decode_sizes,
        filter_chains,
        tracks: tracks_of,
        treatments,
        pre_chains,
        passes,
        origins,
    }
}

/// The chain that runs in the source's own pixels before the fit: the crop.
fn pre_chain(clip: &ExportClip) -> String {
    match clip.crop {
        Some([left, top, right, bottom])
            if left > 0.0 || top > 0.0 || right > 0.0 || bottom > 0.0 =>
        {
            let w = (1.0 - left - right).max(0.1);
            let h = (1.0 - top - bottom).max(0.1);
            // Even sizes, for the same reason `fitted_size` wants them.
            format!(
                "crop=w=floor(iw*{w:.4}/2)*2:h=floor(ih*{h:.4}/2)*2:x=floor(iw*{left:.4}):y=floor(ih*{top:.4})"
            )
        }
        _ => String::new(),
    }
}

/// The clip's FFmpeg chain for one backend: flips first - a flip is a
/// treatment of the picture like any other, and comes first so the effects
/// see the picture the viewer will - then the effects this backend runs as
/// chains, then the transition fades. On the GPU every effect with a shader
/// is left out here and carried by [`shader_passes`] instead.
fn full_chain(clip: &ExportClip, gpu: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if clip.flip_h {
        parts.push("hflip".to_owned());
    }
    if clip.flip_v {
        parts.push("vflip".to_owned());
    }
    let effects = if clip.effects.is_empty() {
        clip.video_filter_chain.clone()
    } else if gpu {
        Catalogue::builtin().video_chain_gpu(&clip.effects)
    } else {
        Catalogue::builtin().video_chain(&clip.effects)
    };
    if !effects.is_empty() {
        parts.push(effects);
    }
    if !clip.transition_chain.is_empty() {
        parts.push(clip.transition_chain.clone());
    }
    parts.join(",")
}

/// The clip's shader passes, for a renderer that runs them.
fn shader_passes(clip: &ExportClip) -> Vec<ShaderPass> {
    Catalogue::builtin().shader_passes(&clip.effects)
}

/// The engine's keys for a flattened clip's animation, or None for none.
fn animation_of(keys: &[ExportKey]) -> Option<Animation> {
    use puppetcat_core::animate::{Ease, Key, Track};
    if keys.is_empty() {
        return None;
    }
    let mut tracks: [Vec<Key>; 5] = Default::default();
    for key in keys {
        let slot = match key.property.as_str() {
            "scale" => 0,
            "offsetX" => 1,
            "offsetY" => 2,
            "rotation" => 3,
            "opacity" => 4,
            _ => continue,
        };
        tracks[slot].push(Key {
            at: key.at,
            value: key.value,
            ease: match key.ease.as_str() {
                "in" => Ease::In,
                "out" => Ease::Out,
                "inOut" => Ease::InOut,
                _ => Ease::Linear,
            },
        });
    }
    let [scale, x, y, rotation, opacity] = tracks;
    let animation = Animation {
        scale: Track::new(scale),
        offset_x: Track::new(x),
        offset_y: Track::new(y),
        rotation: Track::new(rotation),
        opacity: Track::new(opacity),
    };
    (!animation.is_empty()).then_some(animation)
}

/// The source's contain-fitted size inside the output frame, or `None` when
/// the UI never learnt the source's dimensions.
fn fitted_size(request: &ExportRequest, clip: &ExportClip) -> Option<(u32, u32)> {
    let media_width = clip.media_width.filter(|value| *value > 0)?;
    let media_height = clip.media_height.filter(|value| *value > 0)?;
    // What is left after the crop is what gets fitted.
    let (media_width, media_height) = match clip.crop {
        Some([left, top, right, bottom]) => (
            (f64::from(media_width) * (1.0 - left - right).max(0.1))
                .round()
                .max(2.0) as u32,
            (f64::from(media_height) * (1.0 - top - bottom).max(0.1))
                .round()
                .max(2.0) as u32,
        ),
        None => (media_width, media_height),
    };

    let fit = (f64::from(request.width) / f64::from(media_width))
        .min(f64::from(request.height) / f64::from(media_height));
    let width = ((f64::from(media_width) * fit).round() as u32).max(2);
    let height = ((f64::from(media_height) * fit).round() as u32).max(2);
    // Even, because a decoder asked for an odd width may round it itself and
    // then every frame read is misaligned by a pixel's worth of bytes.
    Some((width & !1, height & !1))
}

fn quantise(seconds: f64, rate: FrameRate) -> Rational {
    rate.time_of_frame((seconds * rate.fps().as_f64()).round().max(0.0) as i64)
}

/// One paused-monitor frame: the same clip list the exporter takes, one
/// timestamp, a preview resolution.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewFrameRequest {
    /// The timeline instant to composite, in seconds.
    pub time: f64,
    /// Preview frame width in pixels.
    pub width: u32,
    /// Preview frame height in pixels.
    pub height: u32,
    /// Frame rate numerator - an exact fraction, so 29.97 stays 30000/1001.
    pub rate_num: i64,
    /// Frame rate denominator; see `rate_num`.
    pub rate_den: i64,
    /// The flattened clip list, exactly as an export would take it.
    pub clips: Vec<ExportClip>,
}

/// Composites the true frame at one instant, for the paused monitor.
///
/// The identical plan/composite the exporter runs, fed from the reader pool
/// so scrubbing revisits are cache hits. Fade-to-colour transitions are NOT
/// baked here - their filter frame numbers assume decode-from-clip-start,
/// which pooled seeks break - so the UI keeps drawing its veil, whose shape
/// already matches the exporter's. Returns raw RGBA, exactly
/// `width * height * 4` bytes.
pub fn preview_frame(
    pool: &puppetcat_media::ReaderPool,
    request: &PreviewFrameRequest,
) -> Result<Vec<u8>, String> {
    // The shared compositor, so a caller that asks for several frames (a
    // contact sheet, a run of snapshots) creates the GPU context once.
    let mut guard = preview_compositor()
        .lock()
        .map_err(|_| "the preview compositor is unavailable".to_owned())?;
    let (compositor, gpu) = &mut *guard;
    let sources = preview_sources(pool, request, *gpu)?;
    Ok(sources.composite(&mut **compositor).into_pixels())
}

/// The best compositor the machine has, made once and kept: the GPU where
/// there is one - so a frame drawn by [`preview_frame`] matches the window's,
/// shader effects included - and the CPU reference where there is not.
/// Creating a GPU context costs far more than drawing a frame on it.
fn preview_compositor() -> &'static std::sync::Mutex<(Box<dyn Compositor + Send>, bool)> {
    static COMPOSITOR: std::sync::OnceLock<std::sync::Mutex<(Box<dyn Compositor + Send>, bool)>> =
        std::sync::OnceLock::new();
    COMPOSITOR.get_or_init(|| std::sync::Mutex::new(best_compositor()))
}

/// Which renderer [`preview_frame`] and a full export draw with on this
/// machine, for diagnostics: `"gpu"` or `"cpu"`.
pub fn renderer() -> &'static str {
    match preview_compositor().lock() {
        Ok(guard) if guard.1 => "gpu",
        _ => "cpu",
    }
}

/// The decoded pictures under the playhead and where each goes: what a
/// compositor needs to draw the paused monitor's frame, decoded but not yet
/// drawn, so a caller with a GPU can draw them where they are shown.
pub struct PreviewSources {
    sources: Vec<Source<std::sync::Arc<Frame>>>,
    width: u32,
    height: u32,
    time: Rational,
    treatments: Vec<Treatment>,
}

impl PreviewSources {
    /// The layers, placed the exporter's way, bottom-most first. Bare: a
    /// caller drawing these itself is skipping the treatments, so check
    /// [`PreviewSources::has_treatments`] first.
    pub fn layers(&self) -> Vec<Layer<'_>> {
        let seconds = self.time.as_f64() as f32;
        self.sources
            .iter()
            .map(|source| {
                place_layer(
                    source.frame.as_ref(),
                    source.opacity,
                    &source.transform,
                    self.width,
                    self.height,
                )
                .with_blend(source.blend)
                .with_passes(&source.passes)
                .at_time(seconds)
            })
            .collect()
    }

    /// Whether a layer clip is live at this instant, in which case the frame
    /// cannot be drawn from `layers` alone: see [`PreviewSources::composite`].
    pub fn has_treatments(&self) -> bool {
        self.treatments
            .iter()
            .any(|treatment| treatment.covers(self.time))
    }

    /// The frame, treatments included, drawn with `compositor`.
    pub fn composite(&self, compositor: &mut dyn Compositor) -> Frame {
        let placed: Vec<(Layer<'_>, usize)> = self
            .sources
            .iter()
            .map(|source| {
                (
                    place_layer(
                        source.frame.as_ref(),
                        source.opacity,
                        &source.transform,
                        self.width,
                        self.height,
                    )
                    .with_blend(source.blend)
                    .with_passes(&source.passes)
                    .at_time(self.time.as_f64() as f32),
                    source.track,
                )
            })
            .collect();
        composite_treated(
            compositor,
            self.width,
            self.height,
            self.time,
            &placed,
            &self.treatments,
        )
    }

    /// The output width the layers were placed for.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// The output height the layers were placed for.
    pub fn height(&self) -> u32 {
        self.height
    }
}

/// Decodes the pictures the paused monitor's frame is made of, through the
/// reader pool so scrubbing revisits are cache hits. See [`preview_frame`]
/// for the rules on what counts as a failure.
pub fn preview_sources(
    pool: &puppetcat_media::ReaderPool,
    request: &PreviewFrameRequest,
    gpu: bool,
) -> Result<PreviewSources, String> {
    let rate = FrameRate::new(Rational::new(request.rate_num, request.rate_den));
    let BuiltTimeline {
        timeline,
        stills,
        decode_sizes,
        filter_chains,
        tracks,
        treatments,
        pre_chains,
        passes,
        ..
    } = preview_timeline(request, rate, gpu);
    let time = quantise(request.time, rate);
    let plan = plan_frame(&timeline, time);

    let mut sources: Vec<Source<std::sync::Arc<Frame>>> = Vec::with_capacity(plan.layers.len());
    let mut failures: Vec<String> = Vec::new();
    for layer in &plan.layers {
        let (decode_width, decode_height) = decode_sizes
            .get(&layer.clip)
            .copied()
            .unwrap_or((request.width, request.height));
        let chain = filter_chains.get(&layer.clip).map(String::as_str);
        let pre = pre_chains.get(&layer.clip).map(String::as_str);
        // A source that fails to decode contributes nothing rather than
        // blanking the monitor - same grace the exporter extends.
        match pool.frame_at(
            std::path::Path::new(&layer.media),
            layer.source_time,
            decode_width,
            decode_height,
            stills.contains(&layer.clip),
            chain,
            pre,
        ) {
            Ok(frame) => sources.push(Source {
                frame: match layer.reveal {
                    Some(_) => std::sync::Arc::new(revealed(
                        frame.as_ref().clone(),
                        layer.reveal,
                        plan.width,
                    )),
                    None => frame,
                },
                opacity: layer.opacity,
                transform: layer.transform,
                track: tracks.get(&layer.clip).copied().unwrap_or(0),
                blend: layer.blend,
                passes: passes.get(&layer.clip).cloned().unwrap_or_default(),
            }),
            Err(error) => failures.push(format!("{}: {error}", layer.media.display())),
        }
    }

    // Planned layers with nothing decoded is a failed preview, not a black
    // frame: compositing zero sources yields opaque black, and the caller
    // would draw that "truth" over its own perfectly good approximation. An
    // *empty plan* still composites - a gap in the timeline really is black.
    if sources.is_empty() && !plan.layers.is_empty() {
        return Err(format!(
            "no layer decoded for the paused preview: {}",
            failures.join(" / ")
        ));
    }

    Ok(PreviewSources {
        sources,
        width: request.width,
        height: request.height,
        time,
        treatments,
    })
}

/// The preview's timeline, built the exporter's way.
fn preview_timeline(request: &PreviewFrameRequest, rate: FrameRate, gpu: bool) -> BuiltTimeline {
    let mut resolved = request.clips.clone();
    resolve_transitions(&mut resolved, rate, false);
    let visible: Vec<&ExportClip> = resolved
        .iter()
        .filter(|clip| (clip.kind.is_visual() || clip.kind == ClipKind::Layer) && !clip.hidden)
        .collect();

    // build_timeline reads only the output format off the request; the shim
    // keeps one conversion path rather than a preview-flavoured copy of it.
    let shim = ExportRequest {
        output: String::new(),
        scratch_dir: None,
        width: request.width,
        height: request.height,
        rate_num: request.rate_num,
        rate_den: request.rate_den,
        crf: 18,
        preset: String::new(),
        clips: Vec::new(),
        range: None,
    };
    build_timeline(&shim, rate, &visible, gpu)
}

/// Warms the reader pool for the frames about to be presented.
///
/// The playback stream's decode-ahead half: while the UI presents the frame
/// at `request.time`, this decodes the next `frames` frame instants into the
/// pool's cache so the next pulls are hits, not decode waits. Requests stay
/// monotonic and one frame apart, which is exactly what keeps the pool's
/// readers rolling forward instead of respawning FFmpeg to seek.
///
/// Compositing is skipped - the pull composites - and so are failures: a
/// source that will not decode fails the pull too, and that is the path
/// with an error channel.
pub fn preview_prefetch(
    pool: &puppetcat_media::ReaderPool,
    request: &PreviewFrameRequest,
    frames: u32,
    gpu: bool,
) {
    let rate = FrameRate::new(Rational::new(request.rate_num, request.rate_den));
    let BuiltTimeline {
        timeline,
        stills,
        decode_sizes,
        filter_chains,
        pre_chains,
        ..
    } = preview_timeline(request, rate, gpu);
    let fps = rate.fps().as_f64();

    for ahead in 0..frames {
        let time = request.time + f64::from(ahead) / fps;
        let plan = plan_frame(&timeline, quantise(time, rate));
        for layer in &plan.layers {
            let (decode_width, decode_height) = decode_sizes
                .get(&layer.clip)
                .copied()
                .unwrap_or((request.width, request.height));
            let chain = filter_chains.get(&layer.clip).map(String::as_str);
            let pre = pre_chains.get(&layer.clip).map(String::as_str);
            let _ = pool.frame_at(
                std::path::Path::new(&layer.media),
                layer.source_time,
                decode_width,
                decode_height,
                stills.contains(&layer.clip),
                chain,
                pre,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    /// A treatment on track 1 runs over what track 0 drew and not over what
    /// track 2 draws on top of it, and its strength blends the result back.
    #[test]
    fn a_treatment_covers_the_stack_beneath_its_track_only() {
        fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Frame {
            let mut frame = Frame::black(width, height);
            for pixel in frame.pixels_mut().chunks_exact_mut(4) {
                pixel.copy_from_slice(&rgba);
            }
            frame
        }
        // Red fills the frame on track 0; a small blue square sits on
        // track 2 at the top-left.
        let red = solid(8, 8, [255, 0, 0, 255]);
        let blue = solid(2, 2, [0, 0, 255, 255]);
        let sources = [(Layer::new(&red), 0usize), (Layer::new(&blue), 2usize)];
        let negate = Treatment {
            start: Rational::ZERO,
            end: Rational::from_int(10),
            track: 1,
            chain: "negate".to_owned(),
            passes: Vec::new(),
            strength: 1.0,
            ramp_in: 0.0,
            ramp_out: 0.0,
        };
        let mut compositor = CpuCompositor;
        let out = composite_treated(
            &mut compositor,
            8,
            8,
            Rational::from_int(1),
            &sources,
            std::slice::from_ref(&negate),
        );
        // Red negated is cyan where nothing sits on top...
        let at = |x: usize, y: usize| &out.pixels()[(y * 8 + x) * 4..(y * 8 + x) * 4 + 3];
        assert_eq!(at(7, 7), &[0, 255, 255]);
        // ...and the blue square above the treatment is untouched.
        assert_eq!(at(0, 0), &[0, 0, 255]);

        // At half strength the ground is halfway between red and cyan.
        let half = Treatment {
            strength: 0.5,
            ..negate.clone()
        };
        let out = composite_treated(
            &mut compositor,
            8,
            8,
            Rational::from_int(1),
            &sources,
            &[half],
        );
        let pixel = &out.pixels()[(7 * 8 + 7) * 4..(7 * 8 + 7) * 4 + 3];
        assert!(pixel[0] > 120 && pixel[0] < 136, "{pixel:?}");
        assert!(pixel[1] > 120 && pixel[1] < 136, "{pixel:?}");

        // Outside its span the treatment does nothing.
        let out = composite_treated(
            &mut compositor,
            8,
            8,
            Rational::from_int(20),
            &sources,
            &[negate],
        );
        assert_eq!(at_of(&out, 7, 7), [255, 0, 0]);
        fn at_of(frame: &Frame, x: usize, y: usize) -> [u8; 3] {
            let p = &frame.pixels()[(y * 8 + x) * 4..(y * 8 + x) * 4 + 3];
            [p[0], p[1], p[2]]
        }
    }

    use super::*;

    fn clip(kind: &str, track: usize, start: f64, duration: f64, source_start: f64) -> ExportClip {
        ExportClip {
            path: format!("{kind}.mp4"),
            kind: match kind {
                "audio" => ClipKind::Audio,
                "image" => ClipKind::Image,
                _ => ClipKind::Video,
            },
            start,
            duration,
            source_start,
            audio_track: None,
            track,
            hidden: false,
            muted: false,
            volume: 1.0,
            fade_in: 0.0,
            fade_out: 0.0,
            filter_chain: String::new(),
            speed: 1.0,
            preserve_pitch: true,
            speed_curve: Vec::new(),
            reverse: false,
            animation: Vec::new(),
            flip_h: false,
            flip_v: false,
            blend: String::new(),
            crop: None,
            effects: Vec::new(),
            transition_chain: String::new(),
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            rotation: 0.0,
            opacity: 1.0,
            video_filter_chain: String::new(),
            transition: None,
            video_fade_in: 0.0,
            video_fade_out: 0.0,
            motion_in: None,
            motion_out: None,
            hold_tail: 0.0,
            media_width: None,
            media_duration: None,
            media_height: None,
            has_audio: None,
        }
    }

    fn spec(kind: &str, duration: f64) -> Option<TransitionSpec> {
        Some(TransitionSpec {
            kind: kind.to_owned(),
            duration,
        })
    }

    /// End to end against a real FFmpeg, through the actual `render()` entry
    /// point (bake_fades = true): a black filler clip cross-fading into a
    /// clip trimmed past some cut footage. The source's first 12 frames
    /// (0.4s) are green, standing in for footage the user cut off the
    /// front; the rest is red. The incoming clip is trimmed to start at
    /// source 0.4, right past the green. No output frame may ever be green.
    /// Skips silently without FFmpeg.
    #[test]
    fn a_cross_fade_render_never_shows_cut_footage() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{DecodeOptions, Decoder, EncodeOptions, Encoder, FrameSink};
        use std::sync::atomic::AtomicBool;

        let dir = std::env::temp_dir();
        let black_path = dir.join("manual-check-black.mp4");
        let source_path = dir.join("manual-check-source.mp4");
        let out_path = dir.join("manual-check-out.mp4");

        let Ok(mut enc) = Encoder::create(
            &black_path,
            64,
            64,
            FrameRate::THIRTY,
            &EncodeOptions::default(),
        ) else {
            return; // no ffmpeg here
        };
        for _ in 0..30 {
            enc.write_frame(&Frame::black(64, 64)).expect("writes");
        }
        enc.finish().expect("finishes");

        let mut enc = Encoder::create(
            &source_path,
            64,
            64,
            FrameRate::THIRTY,
            &EncodeOptions::default(),
        )
        .expect("ffmpeg is here, just proved it above");
        for i in 0..90 {
            let mut frame = Frame::black(64, 64);
            if i < 12 {
                frame.fill([0, 255, 0, 255]); // the cut footage
            } else {
                frame.fill([255, 0, 0, 255]); // the kept footage
            }
            enc.write_frame(&frame).expect("writes");
        }
        enc.finish().expect("finishes");

        let mut a = clip("video", 0, 0.0, 1.0, 0.0);
        a.path = black_path.to_string_lossy().into_owned();
        a.media_width = Some(64);
        a.media_height = Some(64);

        let mut b = clip("video", 0, 1.0, 2.0, 0.4);
        b.path = source_path.to_string_lossy().into_owned();
        b.media_width = Some(64);
        b.media_height = Some(64);
        b.transition = spec("cross-fade", 0.5);

        let request = ExportRequest {
            output: out_path.to_string_lossy().into_owned(),
            scratch_dir: None,
            width: 64,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            crf: 23,
            preset: "medium".to_owned(),
            clips: vec![a, b],
            range: None,
        };
        let cancel = AtomicBool::new(false);
        let mut progress = |_: i64, _: i64, _: &'static str| {};
        let reporter = Reporter {
            progress: &mut progress,
            cancel: &cancel,
        };
        let written = render(&request, reporter).expect("renders");

        let mut decoder = Decoder::open(&written, &DecodeOptions::default()).expect("decodes");
        let mut frame_no = 0;
        let mut saw_green = false;
        let mut last_red_frame = None;
        while let Some(frame) = decoder.next_frame().expect("decodes a frame") {
            if let Some([r, g, b, _]) = frame.pixel(32, 32) {
                if g > 150 && r < 100 {
                    saw_green = true;
                    eprintln!("frame {frame_no}: GREEN ({r},{g},{b}) - cut footage leaked!");
                }
                if r > 150 && g < 100 {
                    last_red_frame = Some(frame_no);
                }
            }
            frame_no += 1;
        }

        assert!(!saw_green, "the export must never show the cut footage");
        assert!(
            last_red_frame.is_some(),
            "the kept footage must still show up eventually"
        );
        eprintln!(
            "OK: {frame_no} frames decoded, no green, last confirmed red frame {:?}",
            last_red_frame
        );

        let _ = std::fs::remove_file(&black_path);
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&written);
    }

    /// End to end against a real FFmpeg: a transition between two *different*
    /// files shows both pictures, not a dip through black - whether the first
    /// clip has footage left to run on under the blue one or is used right to
    /// the end of its file and holds its last frame. Skips silently without
    /// FFmpeg.
    #[test]
    fn a_transition_between_different_clips_never_goes_through_black() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{DecodeOptions, Decoder, EncodeOptions, Encoder, FrameSink};
        use std::sync::atomic::AtomicBool;

        let dir = std::env::temp_dir();
        let make = |name: &str, colour: [u8; 4]| -> Option<String> {
            let path = dir.join(name);
            let mut enc =
                Encoder::create(&path, 64, 64, FrameRate::THIRTY, &EncodeOptions::default())
                    .ok()?;
            for _ in 0..90 {
                let mut frame = Frame::black(64, 64);
                frame.fill(colour);
                enc.write_frame(&frame).ok()?;
            }
            enc.finish().ok()?;
            Some(path.to_string_lossy().into_owned())
        };
        let Some(red) = make("puppetcat-motion-red.mp4", [255, 0, 0, 255]) else {
            return; // no ffmpeg here
        };
        let blue = make("puppetcat-motion-blue.mp4", [0, 0, 255, 255]).expect("same encoder");
        let is_red = |p: [u8; 4]| p[0] > 150 && p[2] < 110;
        let is_blue = |p: [u8; 4]| p[2] > 150 && p[0] < 110;

        for (kind, source_start) in ["push", "wipe-left", "wipe-right", "zoom", "cross-fade"]
            .into_iter()
            .flat_map(|kind| [(kind, 0.0), (kind, 2.0)])
        {
            // A clip trimmed short of its file, then one used right to the
            // file's end (nothing left to run on with, so its last frame holds).
            let mut a = clip("video", 0, 0.0, 1.0, source_start);
            a.path = red.clone();
            a.media_width = Some(64);
            a.media_height = Some(64);
            a.media_duration = Some(3.0);
            let mut b = clip("video", 0, 1.0, 1.0, 0.0);
            b.path = blue.clone();
            b.media_width = Some(64);
            b.media_height = Some(64);
            b.media_duration = Some(3.0);
            b.transition = spec(kind, 1.0);

            let out = dir.join(format!("puppetcat-motion-{kind}-{source_start}.mp4"));
            let request = ExportRequest {
                output: out.to_string_lossy().into_owned(),
                scratch_dir: None,
                width: 64,
                height: 64,
                rate_num: 30,
                rate_den: 1,
                crf: 18,
                preset: "medium".to_owned(),
                clips: vec![a, b],
                range: None,
            };
            let cancel = AtomicBool::new(false);
            let mut progress = |_: i64, _: i64, _: &'static str| {};
            let written = render(
                &request,
                Reporter {
                    progress: &mut progress,
                    cancel: &cancel,
                },
            )
            .expect("renders");

            let mut decoder = Decoder::open(&written, &DecodeOptions::default()).expect("decodes");
            let mut frames = Vec::new();
            while let Some(frame) = decoder.next_frame().expect("decodes a frame") {
                frames.push(frame);
            }
            // Through the whole transition (1.0 s to 2.0 s) the left and
            // right edges are always some picture, never the black ground.
            for (index, frame) in frames.iter().enumerate().skip(31).take(26) {
                for x in [3, 60] {
                    let pixel = frame.pixel(x, 32).expect("in range");
                    assert!(
                        pixel[0] > 40 || pixel[1] > 40 || pixel[2] > 40,
                        "{kind} from {source_start}: black at column {x}, frame {index}: {pixel:?}"
                    );
                }
            }
            // Halfway through, a push and the wipes split the frame between the
            // two pictures.
            let mid = frames[45].clone();
            let left = mid.pixel(8, 32).expect("in range");
            let right = mid.pixel(56, 32).expect("in range");
            match kind {
                "push" | "wipe-left" => {
                    assert!(is_red(left) && is_blue(right), "{kind}: {left:?} {right:?}")
                }
                "wipe-right" => {
                    assert!(is_blue(left) && is_red(right), "{kind}: {left:?} {right:?}")
                }
                _ => {}
            }
            // And it ends on the incoming picture.
            let last = frames
                .last()
                .expect("frames")
                .pixel(32, 32)
                .expect("in range");
            assert!(is_blue(last), "{kind}: ends on {last:?}");
            let _ = std::fs::remove_file(&written);
        }
        let _ = std::fs::remove_file(&red);
        let _ = std::fs::remove_file(&blue);
    }

    /// A `scratch_dir` that names a folder other than the output's own must
    /// still land the finished file exactly at `output`, and leave nothing
    /// behind in the scratch folder afterwards. Guards the EP1 regression:
    /// a render that writes for an hour straight to a slow or unreliable
    /// destination can silently lose data partway through - scratch lets
    /// that sustained writing happen somewhere reliable instead, with only
    /// the already-finished file crossing to the real destination. Skips
    /// silently without FFmpeg.
    #[test]
    fn render_with_a_scratch_dir_still_lands_at_output() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink};
        use std::sync::atomic::AtomicBool;

        let root = std::env::temp_dir().join("puppetcat-scratch-dir-test");
        let scratch = root.join("scratch");
        let destination = root.join("destination");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&destination).expect("makes the destination folder");
        // `scratch` is deliberately left uncreated - `render` must make it.

        let source_path = root.join("source.mp4");
        let Ok(mut enc) = Encoder::create(
            &source_path,
            64,
            64,
            FrameRate::THIRTY,
            &EncodeOptions::default(),
        ) else {
            return; // no ffmpeg here
        };
        for _ in 0..30 {
            let mut frame = Frame::black(64, 64);
            frame.fill([255, 0, 0, 255]);
            enc.write_frame(&frame).expect("writes");
        }
        enc.finish().expect("finishes");

        let mut a = clip("video", 0, 0.0, 1.0, 0.0);
        a.path = source_path.to_string_lossy().into_owned();
        a.media_width = Some(64);
        a.media_height = Some(64);

        let output = destination.join("out.mp4");
        let request = ExportRequest {
            output: output.to_string_lossy().into_owned(),
            scratch_dir: Some(scratch.to_string_lossy().into_owned()),
            width: 64,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            crf: 30,
            preset: "ultrafast".to_owned(),
            clips: vec![a],
            range: None,
        };
        let cancel = AtomicBool::new(false);
        let mut progress = |_: i64, _: i64, _: &'static str| {};
        let reporter = Reporter {
            progress: &mut progress,
            cancel: &cancel,
        };
        let written = render(&request, reporter).expect("renders");

        assert_eq!(written, output.to_string_lossy());
        assert!(output.is_file(), "the finished file must be at output");
        assert!(
            std::fs::read_dir(&scratch)
                .expect("scratch dir exists")
                .next()
                .is_none(),
            "nothing should be left behind in the scratch folder"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A range is snapped to the frame grid and kept inside the edit; one
    /// that holds nothing is refused instead of producing an empty file.
    #[test]
    fn frame_span_snaps_clamps_and_refuses_an_empty_range() {
        let rate = FrameRate::THIRTY;
        let range = |start, end| Some(ExportRange { start, end });
        assert_eq!(frame_span(None, rate, 300), Ok((0, 300)));
        assert_eq!(frame_span(range(1.0, 2.0), rate, 300), Ok((30, 60)));
        assert_eq!(frame_span(range(-5.0, 2.0), rate, 300), Ok((0, 60)));
        assert_eq!(frame_span(range(9.0, 50.0), rate, 300), Ok((270, 300)));
        assert!(frame_span(range(2.0, 2.0), rate, 300).is_err());
        assert!(frame_span(range(3.0, 1.0), rate, 300).is_err());
        assert!(frame_span(range(20.0, 30.0), rate, 300).is_err());
        assert!(frame_span(range(f64::NAN, 1.0), rate, 300).is_err());
    }

    /// An export range renders exactly the frames of the edit inside it:
    /// red for the first second of the source, green for the second, blue
    /// for the third, and a range of 1s to 2s must come out all green and
    /// one second long. Skips silently without FFmpeg.
    #[test]
    fn an_export_range_renders_only_that_stretch_of_the_edit() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{DecodeOptions, Decoder, EncodeOptions, Encoder, FrameSink};
        use std::sync::atomic::AtomicBool;

        let root = std::env::temp_dir().join("puppetcat-range-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("makes the test folder");
        let source_path = root.join("source.mp4");
        let Ok(mut enc) = Encoder::create(
            &source_path,
            64,
            64,
            FrameRate::THIRTY,
            &EncodeOptions::default(),
        ) else {
            return; // no ffmpeg here
        };
        for i in 0..90 {
            let mut frame = Frame::black(64, 64);
            frame.fill(match i / 30 {
                0 => [255, 0, 0, 255],
                1 => [0, 255, 0, 255],
                _ => [0, 0, 255, 255],
            });
            enc.write_frame(&frame).expect("writes");
        }
        enc.finish().expect("finishes");

        let mut a = clip("video", 0, 0.0, 3.0, 0.0);
        a.path = source_path.to_string_lossy().into_owned();
        a.media_width = Some(64);
        a.media_height = Some(64);
        let output = root.join("out.mp4");
        let request = ExportRequest {
            output: output.to_string_lossy().into_owned(),
            scratch_dir: None,
            width: 64,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            crf: 30,
            preset: "ultrafast".to_owned(),
            clips: vec![a],
            range: Some(ExportRange {
                start: 1.0,
                end: 2.0,
            }),
        };
        let cancel = AtomicBool::new(false);
        let mut progress = |_: i64, _: i64, _: &'static str| {};
        let reporter = Reporter {
            progress: &mut progress,
            cancel: &cancel,
        };
        let written = render(&request, reporter).expect("renders");

        let mut decoder = Decoder::open(&written, &DecodeOptions::default()).expect("decodes");
        let mut frames = 0;
        while let Some(frame) = decoder.next_frame().expect("decodes a frame") {
            let [r, g, b, _] = frame.pixel(32, 32).expect("a pixel");
            assert!(
                g > 150 && r < 100 && b < 100,
                "frame {frames} is ({r},{g},{b}), not the green second"
            );
            frames += 1;
        }
        assert_eq!(frames, 30, "one second at 30 fps");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The sound of an export range is the same stretch of the same mix:
    /// a 1s range of a 3s clip with sound comes out about one second long
    /// in both streams. Skips silently without the ffmpeg command.
    #[test]
    fn an_export_range_cuts_the_sound_to_the_same_stretch() {
        use std::sync::atomic::AtomicBool;

        let root = std::env::temp_dir().join("puppetcat-range-audio-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("makes the test folder");
        let source_path = root.join("source.mp4");
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=d=3:s=64x64:r=30",
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=d=3",
                "-shortest",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&source_path)
            .status();
        if !made.is_ok_and(|status| status.success()) {
            return; // no ffmpeg command here
        }

        let mut a = clip("video", 0, 0.0, 3.0, 0.0);
        a.path = source_path.to_string_lossy().into_owned();
        a.media_width = Some(64);
        a.media_height = Some(64);
        a.has_audio = Some(true);
        let output = root.join("out.mp4");
        let request = ExportRequest {
            output: output.to_string_lossy().into_owned(),
            scratch_dir: None,
            width: 64,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            crf: 30,
            preset: "ultrafast".to_owned(),
            clips: vec![a],
            range: Some(ExportRange {
                start: 1.0,
                end: 2.0,
            }),
        };
        let cancel = AtomicBool::new(false);
        let mut progress = |_: i64, _: i64, _: &'static str| {};
        let reporter = Reporter {
            progress: &mut progress,
            cancel: &cancel,
        };
        let written = render(&request, reporter).expect("renders");

        let info = puppetcat_media::probe(&written).expect("probes");
        assert!(info.audio.is_some(), "the extract keeps its sound");
        let seconds = info.duration.expect("has a duration").as_f64();
        assert!(
            (seconds - 1.0).abs() < 0.15,
            "a one second range came out {seconds}s long"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `move_finished_file`'s two contracts on the same filesystem, where
    /// `rename` always succeeds and the copy-then-delete fallback (the one
    /// that matters for an actual cross-volume scratch folder, which is not
    /// something a portable test can force) never even runs: a move lands
    /// the content and removes the scratch copy, and a move that cannot
    /// possibly succeed - a destination whose parent does not exist - fails
    /// loudly rather than losing the file.
    #[test]
    fn move_finished_file_moves_or_fails_without_losing_data() {
        let root = std::env::temp_dir().join("puppetcat-move-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("makes the test folder");

        let from = root.join("from");
        std::fs::write(&from, b"finished render").expect("writes the source");
        let to = root.join("to.mp4");
        move_finished_file(&from, &to).expect("moves on the same filesystem");
        assert!(to.is_file());
        assert!(!from.exists(), "a successful move removes the scratch copy");
        assert_eq!(std::fs::read(&to).unwrap(), b"finished render");

        std::fs::write(&from, b"a second render").expect("writes another source");
        let nowhere = root.join("nested").join("to.mp4"); // parent does not exist
        assert!(move_finished_file(&from, &nowhere).is_err());
        assert!(from.exists(), "a failed move must not delete the source");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same fade-from-black cut, but through `preview_frame` - the exact
    /// call the paused monitor and scrub bar make, with `bake_fades = false`
    /// baked into `preview_timeline`. Must show a real ramp, not a hard cut:
    /// the whole point of moving this dissolve onto `video_fade_in`/`_out`
    /// instead of a baked FFmpeg filter is that preview can render it too.
    /// Skips silently without FFmpeg.
    #[test]
    fn preview_shows_the_cross_fade_dissolve_too() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink};

        let dir = std::env::temp_dir();
        let black_path = dir.join("preview-check-black.mp4");
        let source_path = dir.join("preview-check-source.mp4");

        let Ok(mut enc) = Encoder::create(
            &black_path,
            64,
            64,
            FrameRate::THIRTY,
            &EncodeOptions::default(),
        ) else {
            return; // no ffmpeg here
        };
        for _ in 0..30 {
            enc.write_frame(&Frame::black(64, 64)).expect("writes");
        }
        enc.finish().expect("finishes");

        let mut enc = Encoder::create(
            &source_path,
            64,
            64,
            FrameRate::THIRTY,
            &EncodeOptions::default(),
        )
        .expect("ffmpeg is here, just proved it above");
        for i in 0..90 {
            let mut frame = Frame::black(64, 64);
            if i < 12 {
                frame.fill([0, 255, 0, 255]); // the cut footage
            } else {
                frame.fill([255, 0, 0, 255]); // the kept footage
            }
            enc.write_frame(&frame).expect("writes");
        }
        enc.finish().expect("finishes");

        let mut a = clip("video", 0, 0.0, 1.0, 0.0);
        a.path = black_path.to_string_lossy().into_owned();
        a.media_width = Some(64);
        a.media_height = Some(64);

        let mut b = clip("video", 0, 1.0, 2.0, 0.4);
        b.path = source_path.to_string_lossy().into_owned();
        b.media_width = Some(64);
        b.media_height = Some(64);
        b.transition = spec("cross-fade", 0.5);

        let pool = puppetcat_media::ReaderPool::new(16 * 1024 * 1024, 2);
        let centre = (32 * 64 + 32) * 4;
        let red_at = |time: f64| -> u8 {
            let request = PreviewFrameRequest {
                time,
                width: 64,
                height: 64,
                rate_num: 30,
                rate_den: 1,
                clips: vec![a.clone(), b.clone()],
            };
            let bytes = preview_frame(&pool, &request).expect("previews");
            bytes[centre]
        };

        // Well before the dissolve: solid black. Well after it: solid red,
        // the kept footage. In between: rising, not a jump - the ramp
        // itself is the thing that broke.
        let before = red_at(0.9);
        let middle = red_at(1.1);
        let after = red_at(1.4);
        assert!(
            before < 40,
            "before the dissolve should read black, got {before}"
        );
        assert!(
            after > 200,
            "after the dissolve should read the kept footage, got {after}"
        );
        assert!(
            middle > before + 20 && middle < after - 20,
            "the middle of the dissolve should sit between black and full red \
             (a ramp, not a jump), got before={before} middle={middle} after={after}"
        );

        let _ = std::fs::remove_file(&black_path);
        let _ = std::fs::remove_file(&source_path);
    }

    /// `verify_mixed_duration` only reads a container's own duration, so a
    /// plain encoded file stands in fine for a real mixed-audio one - no
    /// need to synthesize an actual audio stream to exercise it. Skips
    /// silently without FFmpeg.
    #[test]
    fn verify_mixed_duration_catches_a_short_write() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink};

        let path = std::env::temp_dir().join("verify-mixed-duration-test.mp4");
        let Ok(mut encoder) =
            Encoder::create(&path, 64, 64, FrameRate::THIRTY, &EncodeOptions::default())
        else {
            return; // no ffmpeg here
        };
        for _ in 0..60 {
            encoder.write_frame(&Frame::black(64, 64)).expect("writes");
        }
        encoder.finish().expect("finishes");

        // 60 frames at 30fps is 2 seconds - well short of a 10-second
        // timeline, exactly the shape a write cut off partway takes.
        let short = verify_mixed_duration(&path, 10.0);
        assert!(
            short.is_err(),
            "a 2s file for a 10s timeline must be rejected"
        );
        assert!(
            short.unwrap_err().contains("disk space"),
            "the error should point at the likely cause"
        );

        // The same file against a timeline it actually covers (within the
        // one-second tolerance) must pass.
        assert!(verify_mixed_duration(&path, 1.5).is_ok());

        let _ = std::fs::remove_file(&path);
    }

    /// End to end against a real FFmpeg: the paused monitor's frame must show
    /// the footage, not an empty composite. Skips silently without FFmpeg.
    #[test]
    fn preview_frame_shows_the_footage_not_black() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink};

        let path = std::env::temp_dir().join("concat-preview-test.mp4");
        let Ok(mut encoder) =
            Encoder::create(&path, 64, 64, FrameRate::THIRTY, &EncodeOptions::default())
        else {
            return; // no ffmpeg here
        };
        for _ in 0..30 {
            let mut frame = Frame::black(64, 64);
            frame.fill([200, 30, 30, 255]);
            encoder.write_frame(&frame).expect("writes");
        }
        encoder.finish().expect("finishes");

        let mut request_clip = clip("video", 0, 0.0, 1.0, 0.0);
        request_clip.path = path.to_string_lossy().into_owned();
        request_clip.media_width = Some(64);
        request_clip.media_height = Some(64);
        let request = PreviewFrameRequest {
            time: 0.5,
            width: 64,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            clips: vec![request_clip],
        };

        let pool = puppetcat_media::ReaderPool::new(16 * 1024 * 1024, 2);
        let bytes = preview_frame(&pool, &request).expect("previews");
        assert_eq!(bytes.len(), 64 * 64 * 4);
        let centre = (32 * 64 + 32) * 4;
        assert!(
            bytes[centre] > 120 && bytes[centre + 1] < 90,
            "centre pixel should be red-ish, got {:?}",
            &bytes[centre..centre + 4],
        );

        // A clip trimmed past its media's end: the paused monitor at that
        // time must show the last real frame, not a black composite and not
        // an error.
        let mut outliving = clip("video", 0, 0.0, 3.0, 0.0);
        outliving.path = path.to_string_lossy().into_owned();
        let late = PreviewFrameRequest {
            time: 2.5,
            width: 64,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            clips: vec![outliving],
        };
        let bytes = preview_frame(&pool, &late).expect("previews past the media's end");
        assert!(
            bytes[centre] > 120 && bytes[centre + 1] < 90,
            "past the end should freeze on the last frame, got {:?}",
            &bytes[centre..centre + 4],
        );

        // A clip with an effect chain: the paused monitor must show the
        // processed pixels, not the raw decode. Negating red footage has to
        // come back cyan-ish.
        let mut effected = clip("video", 0, 0.0, 1.0, 0.0);
        effected.path = path.to_string_lossy().into_owned();
        effected.media_width = Some(64);
        effected.media_height = Some(64);
        effected.video_filter_chain = "negate".to_owned();
        let filtered = PreviewFrameRequest {
            time: 0.5,
            width: 64,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            clips: vec![effected],
        };
        let bytes = preview_frame(&pool, &filtered).expect("previews with a chain");
        assert!(
            bytes[centre] < 90 && bytes[centre + 1] > 120,
            "the chain must be baked into the paused frame, got {:?}",
            &bytes[centre..centre + 4],
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_cross_fade_overlaps_the_incoming_clip_on_its_own_lane() {
        let mut clips = vec![
            clip("video", 0, 0.0, 4.0, 0.0),
            clip("video", 0, 4.0, 4.0, 2.0),
        ];
        clips[1].transition = spec("cross-fade", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);

        let b = &clips[1];
        assert_eq!(b.start, 3.0, "extends backwards over the cut");
        assert_eq!(b.duration, 5.0);
        assert_eq!(
            b.source_start, 1.0,
            "consumes the handle before the in-point"
        );
        assert_eq!(b.video_fade_in, 1.0);
        assert_eq!(b.fade_in, 1.0, "sound rides the picture");
        assert_eq!(clips[0].track, 0, "outgoing stays on its doubled lane");
        assert_eq!(b.track, 1, "incoming sits directly above it");
    }

    #[test]
    fn a_cross_fade_clamps_to_the_available_handle() {
        let mut clips = vec![
            clip("video", 0, 0.0, 4.0, 0.0),
            clip("video", 0, 4.0, 4.0, 0.25),
        ];
        clips[1].transition = spec("cross-fade", 2.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);

        // Only a quarter second of source exists before the in-point, so that
        // is the whole dissolve.
        assert_eq!(clips[1].video_fade_in, 0.25);
        assert_eq!(clips[1].source_start, 0.0);
        assert_eq!(clips[1].start, 3.75);
    }

    #[test]
    fn a_still_needs_no_handle_to_dissolve() {
        let mut clips = vec![
            clip("video", 0, 0.0, 4.0, 0.0),
            clip("image", 0, 4.0, 4.0, 0.0),
        ];
        clips[1].transition = spec("cross-fade", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);
        assert_eq!(clips[1].video_fade_in, 1.0);
        assert_eq!(
            clips[1].source_start, 0.0,
            "a still has no source clock to rewind"
        );
    }

    #[test]
    fn a_cross_fade_over_a_real_cut_holds_the_outgoing_frame_under_the_incoming_head() {
        // The outgoing clip's source ends at 4.0; the incoming clip's
        // source starts at 5.0. The second between them was cut out of the
        // timeline entirely - there is no handle to borrow without
        // resurfacing it. So the incoming clip stays exactly where it is, and
        // the outgoing clip's last frame is held under its head while it
        // fades in. Preview and export must agree, baked or not.
        for bake_fades in [true, false] {
            let mut clips = vec![
                clip("video", 0, 0.0, 4.0, 0.0),
                clip("video", 0, 4.0, 4.0, 5.0),
            ];
            clips[1].transition = spec("cross-fade", 1.0);
            resolve_transitions(&mut clips, FrameRate::THIRTY, bake_fades);

            assert_eq!(clips[1].start, 4.0, "never reaches backwards over the cut");
            assert_eq!(clips[1].source_start, 5.0, "never rewinds into the cut");
            assert_eq!(
                clips[0].duration, 5.0,
                "runs on a second under the next clip"
            );
            assert_eq!(
                clips[0].hold_tail, 1.0,
                "with nothing left to show, it holds"
            );
            assert_eq!(clips[0].video_fade_out, 0.0, "no dip through black");
            assert_eq!(
                clips[1].video_fade_in, 1.0,
                "the incoming clip dissolves in over it"
            );
            assert_eq!(clips[1].track, 1, "on the lane above");
            assert!(
                clips[0].transition_chain.is_empty(),
                "no baked filter needed"
            );
            assert!(clips[1].transition_chain.is_empty());
        }
    }

    #[test]
    fn a_cross_fade_plays_real_footage_past_the_out_point_before_it_holds() {
        let mut clips = vec![
            clip("video", 0, 0.0, 4.0, 0.0),
            clip("video", 0, 4.0, 4.0, 5.0),
        ];
        // 4.4 s of a 4 s clip's file are used: 0.4 s of footage remain.
        clips[0].media_duration = Some(4.4);
        clips[1].transition = spec("cross-fade", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, false);
        assert_eq!(clips[0].duration, 5.0);
        assert!(
            (clips[0].hold_tail - 0.6).abs() < 1e-9,
            "{}",
            clips[0].hold_tail
        );

        // With plenty of footage there is nothing to hold.
        let mut clips = vec![
            clip("video", 0, 0.0, 4.0, 0.0),
            clip("video", 0, 4.0, 4.0, 5.0),
        ];
        clips[0].media_duration = Some(60.0);
        clips[1].transition = spec("cross-fade", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, false);
        assert_eq!(clips[0].hold_tail, 0.0);
    }

    #[test]
    fn a_cross_fade_from_different_media_holds_the_outgoing_clip_under_the_head() {
        // A "fade in from black": the outgoing clip is a solid-colour
        // filler, not a trimmed piece of the incoming clip's own footage.
        // Extending the incoming clip backwards would play whatever comes
        // before its in-point in its OWN source - which is exactly what got
        // trimmed off - so it must not borrow a handle, and must land exactly
        // at the user's trim point regardless of preview vs. export.
        for bake_fades in [true, false] {
            let mut clips = vec![
                clip("video", 0, 0.0, 1.0, 0.0),
                clip("video", 0, 1.0, 4.0, 0.4),
            ];
            clips[0].path = "black.mp4".to_owned();
            clips[1].transition = spec("cross-fade", 0.5);
            resolve_transitions(&mut clips, FrameRate::THIRTY, bake_fades);

            assert_eq!(clips[1].start, 1.0);
            assert_eq!(
                clips[1].source_start, 0.4,
                "starts exactly where the user trimmed it, not earlier"
            );
            assert_eq!(clips[0].duration, 1.5);
            assert_eq!(clips[0].hold_tail, 0.5);
            assert_eq!(clips[1].video_fade_in, 0.5);
        }
    }

    #[test]
    fn a_fade_to_black_splits_across_the_cut_as_fade_filters() {
        let mut clips = vec![
            clip("video", 0, 0.0, 4.0, 0.0),
            clip("video", 0, 4.0, 4.0, 0.0),
        ];
        clips[1].transition = spec("fade-black", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);

        // Half a second each side at 30fps is 15 frames.
        assert_eq!(
            clips[0].transition_chain,
            "fade=t=out:start_frame=105:nb_frames=15"
        );
        assert_eq!(
            clips[1].transition_chain,
            "fade=t=in:start_frame=0:nb_frames=15"
        );
        assert_eq!(clips[1].start, 4.0, "nothing moves for an edge fade");
    }

    #[test]
    fn a_fade_to_white_names_its_colour() {
        let mut clips = vec![
            clip("video", 0, 0.0, 2.0, 0.0),
            clip("video", 0, 2.0, 2.0, 0.0),
        ];
        clips[1].transition = spec("fade-white", 0.5);
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);
        assert!(clips[0].transition_chain.ends_with(":color=white"));
        assert!(clips[1].transition_chain.contains("t=in"));
    }

    #[test]
    fn transition_fades_append_after_the_clips_own_effects() {
        let mut clips = vec![
            clip("video", 0, 0.0, 2.0, 0.0),
            clip("video", 0, 2.0, 2.0, 0.0),
        ];
        clips[1].video_filter_chain = "hue=s=0".to_owned();
        clips[1].transition = spec("fade-black", 0.5);
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);
        // The fade lives beside the effects and joins after them when the
        // decoder's chain is built.
        let chain = full_chain(&clips[1], false);
        assert!(chain.starts_with("hue=s=0,fade=t=in"), "was: {chain}");
    }

    #[test]
    fn a_transition_with_no_adjacent_clip_is_orphaned_not_fatal() {
        let mut clips = vec![
            clip("video", 0, 0.0, 2.0, 0.0),
            clip("video", 0, 5.0, 2.0, 0.0),
        ];
        clips[1].transition = spec("cross-fade", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);
        assert_eq!(clips[1].start, 5.0);
        assert_eq!(clips[1].video_fade_in, 0.0);
    }

    #[test]
    fn track_indices_are_doubled_for_everyone() {
        let mut clips = vec![
            clip("video", 0, 0.0, 2.0, 0.0),
            clip("audio", 3, 0.0, 2.0, 0.0),
        ];
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);
        assert_eq!(clips[0].track, 0);
        assert_eq!(clips[1].track, 6);
    }

    /// Every video effect's FFmpeg chain, at its defaults, must be one FFmpeg
    /// accepts. The catalogue's own fixtures only pin the text of a chain, so
    /// a typo in a manifest passes there and fails on the first export that
    /// takes the CPU path. Skips silently without FFmpeg.
    #[test]
    fn every_video_effect_chain_is_accepted_by_ffmpeg() {
        use puppetcat_core::frame::Frame;
        use puppetcat_effects::manifest::Kind;
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink};

        let path = std::env::temp_dir().join("puppetcat-chain-validity.mp4");
        let Ok(mut encoder) =
            Encoder::create(&path, 64, 64, FrameRate::THIRTY, &EncodeOptions::default())
        else {
            return; // no ffmpeg here
        };
        for _ in 0..4 {
            let mut frame = Frame::black(64, 64);
            frame.fill([30, 200, 40, 255]);
            encoder.write_frame(&frame).expect("writes");
        }
        encoder.finish().expect("finishes");

        let catalogue = Catalogue::builtin();
        let mut failures = Vec::new();
        for package in catalogue
            .of_kind(Kind::Effect)
            .chain(catalogue.of_kind(Kind::Filter))
        {
            let chain = catalogue.video_chain(&[AppliedFilter {
                id: package.id().to_owned(),
                params: Default::default(),
                enabled: true,
            }]);
            // A chain with labelled links (glow, mirror) is refused at the
            // decoder by design and carried by its shader instead.
            if chain.is_empty() || puppetcat_media::audio::validate_chain(&chain).is_err() {
                continue;
            }
            let options = DecodeOptions::default()
                .scaled_to(64, 64)
                .filtered(chain.clone());
            let read = Decoder::open(&path, &options).and_then(|mut d| d.next_frame());
            if !matches!(read, Ok(Some(_))) {
                failures.push(format!("{}: {chain}", package.id()));
            }
        }
        let _ = std::fs::remove_file(&path);
        assert!(failures.is_empty(), "FFmpeg rejected: {failures:#?}");
    }

    #[test]
    fn an_unknown_transition_kind_renders_as_a_plain_cut() {
        let mut clips = vec![
            clip("video", 0, 0.0, 2.0, 0.0),
            clip("video", 0, 2.0, 2.0, 0.0),
        ];
        clips[1].transition = spec("spiral", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, true);
        assert_eq!(clips[1].start, 2.0);
        assert!(clips[1].video_filter_chain.is_empty());
        assert!(clips[1].motion_in.is_none());
    }

    #[test]
    fn a_motion_transition_with_a_handle_overlaps_and_moves_both_clips() {
        for (id, kind) in [
            ("wipe-left", MotionKind::WipeLeft),
            ("wipe-right", MotionKind::WipeRight),
            ("push", MotionKind::Push),
            ("zoom", MotionKind::Zoom),
        ] {
            // Continuous footage: the incoming clip has two seconds of
            // source before its in-point, all of it already on the timeline.
            let mut clips = vec![
                clip("video", 0, 0.0, 2.0, 0.0),
                clip("video", 0, 2.0, 2.0, 2.0),
            ];
            clips[1].transition = spec(id, 1.0);
            resolve_transitions(&mut clips, FrameRate::THIRTY, false);
            assert_eq!(clips[1].start, 1.0, "{id}: starts a second early");
            assert_eq!(clips[1].track, 1, "{id}: on the lane above");
            assert_eq!(clips[1].motion_in, Some((kind, 1.0)), "{id}");
            assert_eq!(clips[0].motion_out, Some((kind, 1.0)), "{id}");
            // Only a zoom is also a dissolve.
            let dissolves = if kind == MotionKind::Zoom { 1.0 } else { 0.0 };
            assert_eq!(clips[1].video_fade_in, dissolves, "{id}");
            assert_eq!(clips[0].video_fade_out, 0.0, "{id}");
        }
    }

    #[test]
    fn a_motion_transition_without_a_handle_still_shows_both_clips_at_once() {
        let mut clips = vec![
            clip("video", 0, 0.0, 2.0, 0.0),
            clip("video", 0, 2.0, 2.0, 0.0),
        ];
        clips[1].path = "other.mp4".to_owned();
        clips[1].transition = spec("push", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, false);
        assert_eq!(clips[1].start, 2.0, "the cut is not moved");
        assert_eq!(clips[0].motion_out, Some((MotionKind::Push, 1.0)));
        assert_eq!(clips[1].motion_in, Some((MotionKind::Push, 1.0)));
        assert_eq!(clips[0].hold_tail, 1.0);
    }

    #[test]
    fn the_black_at_each_end_of_a_fade_is_the_same_size() {
        // Black stills either side of a film, as Fade in and out lays them.
        let mut clips = vec![
            clip("image", 0, 0.0, 1.0, 0.0),
            clip("video", 0, 1.0, 10.0, 0.0),
            clip("image", 0, 11.0, 1.0, 0.0),
        ];
        clips[1].transition = spec("cross-fade", 0.5);
        clips[2].transition = spec("cross-fade", 0.5);
        resolve_transitions(&mut clips, FrameRate::THIRTY, false);
        let (intro, film, outro) = (&clips[0], &clips[1], &clips[2]);
        // Each black runs its second for itself and half a second under the
        // film's dissolve: 1.5 s of black at either end.
        assert_eq!(intro.duration, 1.5);
        assert_eq!(outro.duration, 1.5);
        assert_eq!(
            intro.start + intro.duration,
            1.5,
            "the head's black ends 1.5 s in"
        );
        assert_eq!(
            outro.start, 10.5,
            "the tail's black starts 1.5 s from the end"
        );
        assert_eq!(
            film.video_fade_in, 0.5,
            "the film fades in over the head's black"
        );
        // The tail's black lands on the lane below the film, so the film fades
        // out over it - the same dissolve, seen from the other side.
        assert_eq!(film.video_fade_out, 0.5);
        assert_eq!(outro.video_fade_in, 0.0);
    }

    /// End to end against a real FFmpeg: a one-pixel black still with no
    /// stated shape - the black of a fade - covers the whole of a wide frame,
    /// corners included, rather than sitting in it as a square. Skips
    /// silently without FFmpeg.
    #[test]
    fn a_still_after_a_film_on_the_same_lane_replaces_its_last_frame() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink};

        let dir = std::env::temp_dir();
        let tag = std::process::id();
        let film = dir.join(format!("puppetcat-film-then-still-{tag}.mp4"));
        let Ok(mut enc) =
            Encoder::create(&film, 64, 48, FrameRate::THIRTY, &EncodeOptions::default())
        else {
            return; // no ffmpeg here
        };
        for _ in 0..30 {
            let mut frame = Frame::black(64, 48);
            frame.fill([255, 0, 0, 255]);
            enc.write_frame(&frame).expect("writes");
        }
        enc.finish().expect("finishes");
        let mut green = Frame::black(64, 48);
        green.fill([0, 255, 0, 255]);
        let jpeg = dir.join(format!("puppetcat-film-then-still-{tag}.jpg"));
        std::fs::write(&jpeg, puppetcat_media::jpeg(&green, 90).expect("jpeg")).expect("writes");
        let png = dir.join(format!("puppetcat-film-then-still-{tag}.png"));
        std::fs::write(&png, puppetcat_media::png(&green).expect("png")).expect("writes");

        for still in [&jpeg, &png] {
            let mut a = clip("video", 0, 0.0, 1.0, 0.0);
            a.path = film.to_string_lossy().into_owned();
            a.media_width = Some(64);
            a.media_height = Some(48);
            let mut b = clip("image", 0, 1.0, 1.0, 0.0);
            b.path = still.to_string_lossy().into_owned();
            b.media_width = Some(64);
            b.media_height = Some(48);

            let pool = puppetcat_media::ReaderPool::new(16 * 1024 * 1024, 2);
            let centre = (24 * 64 + 32) * 4;
            for time in [0.5, 1.0, 1.5, 1.9] {
                let request = PreviewFrameRequest {
                    time,
                    width: 64,
                    height: 48,
                    rate_num: 30,
                    rate_den: 1,
                    clips: vec![a.clone(), b.clone()],
                };
                let bytes = preview_frame(&pool, &request).expect("previews");
                let pixel = &bytes[centre..centre + 3];
                if time < 1.0 {
                    assert!(
                        pixel[0] > 200 && pixel[1] < 60,
                        "{still:?} at {time}: {pixel:?}"
                    );
                } else {
                    assert!(
                        pixel[1] > 200 && pixel[0] < 60,
                        "{still:?} at {time} still shows the film: {pixel:?}"
                    );
                }
            }
        }
        for path in [&film, &jpeg, &png] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn a_one_pixel_black_still_covers_a_wide_frame() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{DecodeOptions, Decoder, EncodeOptions, Encoder, FrameSink};
        use std::sync::atomic::AtomicBool;

        let dir = std::env::temp_dir();
        let film = dir.join("puppetcat-wide-film.mp4");
        let Ok(mut enc) =
            Encoder::create(&film, 96, 54, FrameRate::THIRTY, &EncodeOptions::default())
        else {
            return; // no ffmpeg here
        };
        for _ in 0..30 {
            let mut frame = Frame::black(96, 54);
            frame.fill([255, 0, 0, 255]);
            enc.write_frame(&frame).expect("writes");
        }
        enc.finish().expect("finishes");
        let black = dir.join("puppetcat-black-1x1.png");
        let bytes = puppetcat_media::png(&Frame::black(1, 1)).expect("encodes a png");
        std::fs::write(&black, bytes).expect("writes the png");

        let mut under = clip("video", 0, 0.0, 1.0, 0.0);
        under.path = film.to_string_lossy().into_owned();
        under.media_width = Some(96);
        under.media_height = Some(54);
        // The black sits on the lane above, over the whole second, with no
        // media shape: exactly what the flattener hands over for it.
        let mut over = clip("image", 1, 0.0, 1.0, 0.0);
        over.path = black.to_string_lossy().into_owned();

        let out = dir.join("puppetcat-wide-out.mp4");
        let request = ExportRequest {
            output: out.to_string_lossy().into_owned(),
            scratch_dir: None,
            width: 96,
            height: 54,
            rate_num: 30,
            rate_den: 1,
            crf: 18,
            preset: "medium".to_owned(),
            clips: vec![under, over],
            range: None,
        };
        let cancel = AtomicBool::new(false);
        let mut progress = |_: i64, _: i64, _: &'static str| {};
        let written = render(
            &request,
            Reporter {
                progress: &mut progress,
                cancel: &cancel,
            },
        )
        .expect("renders");
        let mut decoder = Decoder::open(&written, &DecodeOptions::default()).expect("decodes");
        let frame = decoder.next_frame().expect("decodes").expect("a frame");
        for (x, y) in [(2, 2), (93, 2), (2, 51), (93, 51), (48, 27)] {
            let pixel = frame.pixel(x, y).expect("in range");
            assert!(pixel[0] < 60, "({x},{y}) still shows the film: {pixel:?}");
        }
        let _ = std::fs::remove_file(&film);
        let _ = std::fs::remove_file(&black);
        let _ = std::fs::remove_file(&written);
    }

    /// End to end against a real FFmpeg: in a chain of cross-fades across three
    /// different files, EVERY cut blends its two pictures - not just the first.
    /// The lanes alternate along a chain, and a dissolve that fades the wrong
    /// clip is invisible and shows as a hard cut. Skips silently without
    /// FFmpeg.
    #[test]
    fn every_cut_in_a_chain_of_cross_fades_blends_its_two_pictures() {
        use puppetcat_core::frame::Frame;
        use puppetcat_media::{DecodeOptions, Decoder, EncodeOptions, Encoder, FrameSink};
        use std::sync::atomic::AtomicBool;

        let dir = std::env::temp_dir();
        let make = |name: &str, colour: [u8; 4]| -> Option<String> {
            let path = dir.join(name);
            let mut enc =
                Encoder::create(&path, 64, 64, FrameRate::THIRTY, &EncodeOptions::default())
                    .ok()?;
            for _ in 0..150 {
                let mut frame = Frame::black(64, 64);
                frame.fill(colour);
                enc.write_frame(&frame).ok()?;
            }
            enc.finish().ok()?;
            Some(path.to_string_lossy().into_owned())
        };
        let Some(red) = make("puppetcat-chain-red.mp4", [255, 0, 0, 255]) else {
            return; // no ffmpeg here
        };
        let blue = make("puppetcat-chain-blue.mp4", [0, 0, 255, 255]).expect("same encoder");
        let green = make("puppetcat-chain-green.mp4", [0, 255, 0, 255]).expect("same encoder");

        let mut clips = Vec::new();
        for (index, path) in [&red, &blue, &green].into_iter().enumerate() {
            let mut c = clip("video", 0, index as f64 * 2.0, 2.0, 0.0);
            c.path = path.clone();
            c.media_width = Some(64);
            c.media_height = Some(64);
            c.media_duration = Some(5.0);
            if index > 0 {
                c.transition = spec("cross-fade", 1.0);
            }
            clips.push(c);
        }
        let out = dir.join("puppetcat-chain-out.mp4");
        let request = ExportRequest {
            output: out.to_string_lossy().into_owned(),
            scratch_dir: None,
            width: 64,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            crf: 18,
            preset: "medium".to_owned(),
            clips,
            range: None,
        };
        let cancel = AtomicBool::new(false);
        let mut progress = |_: i64, _: i64, _: &'static str| {};
        let written = render(
            &request,
            Reporter {
                progress: &mut progress,
                cancel: &cancel,
            },
        )
        .expect("renders");
        let mut decoder = Decoder::open(&written, &DecodeOptions::default()).expect("decodes");
        let mut frames = Vec::new();
        while let Some(frame) = decoder.next_frame().expect("a frame") {
            frames.push(frame);
        }
        // Each overlap starts at the cut and lasts a second; halfway through
        // it both colours are present at once. First cut at 2.0 s: red into
        // blue; second cut at 4.0 s: blue into green.
        let mid_first = frames[75].pixel(32, 32).expect("in range");
        assert!(
            mid_first[0] > 60 && mid_first[2] > 60,
            "first cut is a hard cut: {mid_first:?}"
        );
        let mid_second = frames[135].pixel(32, 32).expect("in range");
        assert!(
            mid_second[1] > 60 && mid_second[2] > 60,
            "second cut is a hard cut: {mid_second:?}"
        );
        // And the picture is never black through either.
        for (index, frame) in frames.iter().enumerate().take(90).skip(62) {
            let p = frame.pixel(32, 32).expect("in range");
            assert!(
                p[0] > 40 || p[1] > 40 || p[2] > 40,
                "black at frame {index}: {p:?}"
            );
        }
        for path in [&red, &blue, &green] {
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_file(&written);
    }

    #[test]
    fn a_motion_between_different_clips_runs_the_outgoing_clip_on_under_the_incoming() {
        // Two different files; the first was trimmed to 2 s of a 10 s file,
        // so it has footage after its out-point to show during the push.
        let mut clips = vec![
            clip("video", 0, 0.0, 2.0, 0.0),
            clip("video", 0, 2.0, 2.0, 0.0),
        ];
        clips[0].media_duration = Some(10.0);
        clips[1].path = "other.mp4".to_owned();
        clips[1].transition = spec("push", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, false);
        assert_eq!(
            clips[0].duration, 3.0,
            "runs on a second under the next clip"
        );
        assert_eq!(clips[1].start, 2.0, "the incoming clip keeps its timing");
        assert_eq!(clips[1].track, 1, "and sits on the lane above");
        assert_eq!(clips[0].motion_out, Some((MotionKind::Push, 1.0)));
        assert_eq!(clips[1].motion_in, Some((MotionKind::Push, 1.0)));
        assert_eq!(clips[0].video_fade_out, 0.0, "no dip through black");
    }

    #[test]
    fn a_motion_holds_the_last_frame_when_the_outgoing_clip_has_no_footage_left() {
        let mut clips = vec![
            clip("video", 0, 0.0, 2.0, 0.0),
            clip("video", 0, 2.0, 2.0, 0.0),
        ];
        clips[0].media_duration = Some(2.0); // used right to its end
        clips[1].path = "other.mp4".to_owned();
        clips[1].transition = spec("wipe-left", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, false);
        assert_eq!(clips[0].duration, 3.0);
        assert_eq!(clips[0].hold_tail, 1.0, "the whole overlap is a held frame");
        assert_eq!(clips[0].motion_out, Some((MotionKind::WipeLeft, 1.0)));
        assert_eq!(clips[1].motion_in, Some((MotionKind::WipeLeft, 1.0)));
    }

    #[test]
    fn a_motion_after_a_still_always_has_footage_to_run_on() {
        let mut clips = vec![
            clip("image", 0, 0.0, 2.0, 0.0),
            clip("video", 0, 2.0, 2.0, 0.0),
        ];
        clips[1].transition = spec("zoom", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, false);
        assert_eq!(clips[0].duration, 3.0);
        assert_eq!(clips[1].video_fade_in, 1.0, "a zoom also dissolves");
    }

    /// No two visible clips may overlap on one lane: the compositor shows one
    /// clip per lane at a time, so an overlap hides one picture of a
    /// transition and the other fades in alone over black.
    fn assert_no_overlap_on_a_lane(clips: &[ExportClip]) {
        for (i, a) in clips.iter().enumerate() {
            for b in &clips[i + 1..] {
                if a.track != b.track || a.hidden || b.hidden {
                    continue;
                }
                let overlap =
                    a.start.max(b.start) < (a.start + a.duration).min(b.start + b.duration) - 1e-9;
                assert!(
                    !overlap,
                    "lane {}: [{:.2}+{:.2}] overlaps [{:.2}+{:.2}]",
                    a.track, a.start, a.duration, b.start, b.duration
                );
            }
        }
    }

    #[test]
    fn a_dissolve_fades_whichever_clip_is_on_top_along_a_chain() {
        // A -> B -> C by cross-fade. B is drawn above A, so B fades in; C
        // lands on the lane below B, so B fades out instead - a fade-in
        // underneath an opaque B would never be seen.
        let mut clips = vec![
            clip("video", 0, 0.0, 3.0, 0.0),
            clip("video", 0, 3.0, 3.0, 0.0),
            clip("video", 0, 6.0, 3.0, 0.0),
        ];
        for c in &mut clips {
            c.media_duration = Some(100.0);
        }
        clips[1].path = "b.mp4".to_owned();
        clips[2].path = "c.mp4".to_owned();
        clips[1].transition = spec("cross-fade", 1.0);
        clips[2].transition = spec("cross-fade", 1.0);
        resolve_transitions(&mut clips, FrameRate::THIRTY, false);
        let (a, b, c) = (&clips[0], &clips[1], &clips[2]);
        assert!(b.track > a.track && c.track < b.track);
        assert_eq!(b.video_fade_in, 1.0, "B is above A: it fades in");
        assert_eq!(a.video_fade_out, 0.0);
        assert_eq!(b.video_fade_out, 1.0, "B is above C: it fades out");
        assert_eq!(
            c.video_fade_in, 0.0,
            "C is below B: fading it in would not show"
        );
    }

    #[test]
    fn a_chain_of_transitions_alternates_lanes_so_no_two_clips_share_one() {
        for kind in ["cross-fade", "push", "zoom", "wipe-left"] {
            // Four adjacent clips of two files, each cut carrying a
            // transition, as a real edit has: no stretch of the chain may put
            // two clips on one lane, or one picture of a transition vanishes.
            let mut clips = vec![
                clip("video", 0, 0.0, 3.0, 0.0),
                clip("video", 0, 3.0, 3.0, 0.0),
                clip("video", 0, 6.0, 3.0, 3.0),
                clip("video", 0, 9.0, 3.0, 3.0),
            ];
            clips[1].path = "other.mp4".to_owned();
            clips[3].path = "other.mp4".to_owned();
            for c in &mut clips {
                c.media_duration = Some(100.0);
            }
            for c in clips.iter_mut().skip(1) {
                c.transition = spec(kind, 1.0);
            }
            resolve_transitions(&mut clips, FrameRate::THIRTY, false);
            assert_no_overlap_on_a_lane(&clips);
            assert!(
                clips.iter().all(|c| c.track <= 1),
                "{kind}: stays on its pair of lanes"
            );
            // Each incoming clip is on a different lane from the clip it
            // transitions from, so both pictures can be drawn.
            for pair in clips.windows(2) {
                assert_ne!(
                    pair[0].track, pair[1].track,
                    "{kind}: a cut's clips share a lane"
                );
            }
        }
    }

    #[test]
    fn a_wipe_hides_the_columns_it_has_not_uncovered() {
        let mut frame = Frame::black(10, 2);
        frame.fill([200, 100, 50, 255]);
        let shown = revealed(frame.clone(), Some((0.3, 0.7)), 10);
        for x in 0..10 {
            let alpha = shown.pixel(x, 1).expect("in range")[3];
            assert_eq!(alpha == 255, (3..7).contains(&x), "column {x}");
        }
        assert!(revealed(frame.clone(), None, 10) == frame);

        // A picture narrower than the frame is centred in it: a 4-wide
        // picture in a 10-wide frame spans frame columns 3..7.
        let mut narrow = Frame::black(4, 1);
        narrow.fill([1, 2, 3, 255]);
        let shown = revealed(narrow, Some((0.5, 1.0)), 10);
        let visible: Vec<u32> = (0..4)
            .filter(|x| shown.pixel(*x, 0).expect("in range")[3] == 255)
            .collect();
        assert_eq!(visible, vec![2, 3], "frame columns 5..7 are picture 2..4");
    }
}
