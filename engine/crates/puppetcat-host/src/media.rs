// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Media as the window sees it: what a file is, its waveform, its
//! filmstrip, a project's poster - and the caches beside the project that
//! keep each of those from being computed twice.

use std::path::{Path, PathBuf};

use puppetcat_core::frame::Frame;
use puppetcat_core::time::Rational;
use puppetcat_media::{DecodeOptions, Decoder, FrameSource, SeekableSource};
use serde::Serialize;

use crate::projects;

/// A video stream, as the UI sees it.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct VideoStreamInfo {
    /// Stream index within the file.
    pub index: u32,
    /// Codec short name.
    pub codec: String,
    /// Displayed width in pixels.
    pub width: u32,
    /// Displayed height in pixels.
    pub height: u32,
    /// Decimal fps, for display only.
    pub frame_rate: f64,
    /// The exact fraction the engine actually works in, e.g. "30000/1001".
    pub frame_rate_fraction: String,
}

/// An audio stream, as the UI sees it.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamInfo {
    /// Stream index within the file.
    pub index: u32,
    /// Codec short name.
    pub codec: String,
    /// Samples per second.
    pub sample_rate: u32,
    /// Channel count.
    pub channels: u32,
    /// Language tag from the container, when it states one.
    pub language: Option<String>,
    /// Stream title from the container, when it states one.
    pub title: Option<String>,
}

impl From<puppetcat_media::probe::AudioStream> for AudioStreamInfo {
    fn from(audio: puppetcat_media::probe::AudioStream) -> Self {
        Self {
            index: audio.index,
            codec: audio.codec,
            sample_rate: audio.sample_rate,
            channels: audio.channels,
            language: audio.language,
            title: audio.title,
        }
    }
}

/// What [`probe`] hands back.
#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MediaSummary {
    /// The file, as given.
    pub path: String,
    /// Container duration in seconds, when the container states one.
    pub duration: Option<f64>,
    /// What the file is.
    pub kind: puppetcat_project::model::MediaKind,
    /// First video stream, if any.
    pub video: Option<VideoStreamInfo>,
    /// First audio stream, if any.
    pub audio: Option<AudioStreamInfo>,
    /// Every audio stream in file order; a clip's audio track indexes this.
    /// More than one means the file carries alternates (languages, commentary,
    /// separate mics) and the clip can choose.
    pub audio_tracks: Vec<AudioStreamInfo>,
}

impl MediaSummary {
    /// The bin entry this file becomes, named after its basename.
    pub fn to_new_media(&self) -> puppetcat_project::commands::NewMedia {
        puppetcat_project::commands::NewMedia {
            path: self.path.clone(),
            name: Path::new(&self.path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.path.clone()),
            duration: self.duration,
            kind: self.kind,
            width: self.video.as_ref().map(|video| video.width),
            height: self.video.as_ref().map(|video| video.height),
            frame_rate: self.video.as_ref().map(|video| video.frame_rate),
            frame_rate_fraction: self
                .video
                .as_ref()
                .map(|video| video.frame_rate_fraction.clone()),
            video_codec: self.video.as_ref().map(|video| video.codec.clone()),
            audio_codec: self.audio.as_ref().map(|audio| audio.codec.clone()),
            has_audio: self.audio.is_some(),
        }
    }
}

/// Extensions PuppetCat is willing to treat as stills.
const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "bmp", "tif", "tiff", "avif", "heic", "heif", "gif",
];

/// Decides whether a file is footage, sound or a still.
///
/// Extension first, because that is what the user means by "a png", and the
/// demuxer is genuinely ambiguous here: a PNG presents as a one-frame video
/// stream, usually with a frame rate of 25/1 invented by the demuxer.
///
/// The duration check is what separates a still from an animation. An animated
/// GIF or WebP reports a duration of two frames or more; a single image
/// reports none, or exactly one frame - FFmpeg's `image2` demuxer, which reads
/// JPEGs, states one frame at its invented 25 fps (0.04s). It is a heuristic,
/// and a deliberately conservative one - misreading an animation as a still
/// shows its first frame rather than failing.
fn classify(info: &puppetcat_media::MediaInfo) -> puppetcat_project::model::MediaKind {
    use puppetcat_project::model::MediaKind;
    let Some(video) = &info.video else {
        return MediaKind::Audio;
    };

    let extension = info
        .path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    let duration = info.duration.map(|duration| duration.as_f64());
    let fps = video.frame_rate.fps().as_f64();
    if IMAGE_EXTENSIONS.contains(&extension.as_str()) && at_most_one_frame(duration, fps) {
        MediaKind::Image
    } else {
        MediaKind::Video
    }
}

/// No duration, or no longer than a single frame at `fps`: what a still
/// looks like to a demuxer. Half a frame of slack absorbs rounding in the
/// container's time base.
fn at_most_one_frame(duration: Option<f64>, fps: f64) -> bool {
    match duration {
        None => true,
        Some(seconds) => fps > 0.0 && seconds * fps <= 1.5,
    }
}

impl From<puppetcat_media::MediaInfo> for MediaSummary {
    fn from(info: puppetcat_media::MediaInfo) -> Self {
        Self {
            kind: classify(&info),
            path: info.path.to_string_lossy().into_owned(),
            // Exact rational time stops at this boundary: the document is
            // f64 seconds, and the UI only ever displays these numbers.
            duration: info.duration.map(|duration| duration.as_f64()),
            video: info.video.map(|video| VideoStreamInfo {
                index: video.index,
                codec: video.codec,
                width: video.width,
                height: video.height,
                frame_rate: video.frame_rate.fps().as_f64(),
                frame_rate_fraction: format!(
                    "{}/{}",
                    video.frame_rate.fps().numerator(),
                    video.frame_rate.fps().denominator()
                ),
            }),
            audio: info.audio.map(AudioStreamInfo::from),
            audio_tracks: info
                .audio_tracks
                .into_iter()
                .map(AudioStreamInfo::from)
                .collect(),
        }
    }
}

/// Reports what is inside a media file. Opening a file on a slow or network
/// volume takes real time, so call this off the UI thread.
pub fn probe(path: &str) -> Result<MediaSummary, String> {
    puppetcat_media::probe(path)
        .map(MediaSummary::from)
        .map_err(describe)
}

/// The most [`read_bytes`] will hand back at once.
///
/// Its callers decode still images and register fonts - assets that are
/// megabytes, not gigabytes. The cap is what keeps the function from quietly
/// growing into a whole-disk read primitive.
pub const MEDIA_READ_CAP: u64 = 64 * 1024 * 1024;

/// Reads a whole file, refusing anything past [`MEDIA_READ_CAP`].
pub fn read_bytes(path: &str) -> Result<Vec<u8>, String> {
    let size = std::fs::metadata(path)
        .map_err(|error| format!("could not read {path}: {error}"))?
        .len();
    if size > MEDIA_READ_CAP {
        return Err(format!(
            "refusing to read {path}: {size} bytes is over the {MEDIA_READ_CAP} byte limit"
        ));
    }
    std::fs::read(path).map_err(|error| format!("could not read {path}: {error}"))
}

/// Resolution of the cached waveform.
///
/// 200 buckets per second is roughly two buckets per pixel at the default
/// timeline zoom, which is enough that the drawn shape does not visibly
/// change as you zoom in a step or two, without storing the whole decoded
/// file.
pub const PEAKS_BUCKETS_PER_SECOND: u32 = 200;

/// Waveform peaks for one media file: engine-decoded, project-cached.
///
/// The engine streams the decode into min/max buckets, so neither the file
/// nor its samples are ever resident. The result is cached in the project's
/// `cache/` folder under a key derived from the path, and served from there
/// on every later call; `project: None` (an unsaved session) just skips the
/// cache.
pub fn peaks(path: &str, project: Option<&str>) -> Result<puppetcat_media::peaks::Peaks, String> {
    use puppetcat_media::peaks::Peaks;

    let cached = project.and_then(|project| artwork_file(project, &peaks_key(path)).ok());
    if let Some(file) = &cached
        && let Ok(bytes) = std::fs::read(file)
        && let Some(peaks) = Peaks::decode(&bytes)
    {
        // A corrupt entry falls through to regeneration rather than being
        // served.
        return Ok(peaks);
    }

    let peaks = puppetcat_media::peaks::extract(Path::new(path), None, PEAKS_BUCKETS_PER_SECOND)
        .map_err(describe)?;

    // Best-effort, like every artwork write: a failed cache write only
    // means decoding again next launch.
    if let Some(file) = &cached {
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(file, peaks.encode());
    }
    Ok(peaks)
}

// ── proxies ──────────────────────────────────────────────────────────────
//
// A proxy is a small, cheap-to-decode copy of a heavy video - 4K HEVC from
// a phone takes several times its own length to decode on a handheld's
// CPU, a 540p H.264 copy a twentieth of it. The monitor and playback read
// the proxy where one is ready; export always reads the original. The copy
// is made once, in the project's `cache/`, and is the same picture at the
// same instants: decoded upright, paced to a constant rate from the
// original's own timestamps, so a source time means the same frame in both.

/// The proxy's short side, in pixels.
const PROXY_SHORT_SIDE: u32 = 540;
/// The proxy's long side at most, for a very wide or tall frame.
const PROXY_LONG_SIDE: u32 = 960;
/// The fastest rate a proxy keeps; a 120 fps phone clip previews at this.
const PROXY_MAX_FPS: f64 = 30.0;

/// Whether `summary` is footage heavy enough to preview from a proxy:
/// more pixels a second than 720p at 30 fps. Stills and sound never are.
pub fn needs_proxy(summary: &MediaSummary) -> bool {
    use puppetcat_project::model::MediaKind;
    summary.kind == MediaKind::Video
        && summary
            .video
            .as_ref()
            .is_some_and(|video| heavy(video.width, video.height, video.frame_rate))
}

/// [`needs_proxy`] from a media item's recorded shape, for callers that
/// hold the document rather than a fresh probe.
pub fn heavy(width: u32, height: u32, frame_rate: f64) -> bool {
    f64::from(width) * f64::from(height) * frame_rate.max(1.0) > 1280.0 * 720.0 * 30.5
}

/// The cache filename for `path`'s proxy. The file's size and modification
/// time ride in it, so a file replaced under the same name gets a new proxy
/// rather than yesterday's picture.
fn proxy_key(path: &str) -> String {
    let stamp = std::fs::metadata(path)
        .map(|meta| {
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_secs());
            format!("{}:{modified}", meta.len())
        })
        .unwrap_or_default();
    format!(
        "{:016x}-p{PROXY_SHORT_SIDE}.mp4",
        fnv1a(format!("{path}\0{stamp}").as_bytes())
    )
}

/// `path`'s finished proxy in `project`, if one has been made.
pub fn existing_proxy(path: &str, project: &str) -> Option<String> {
    let file = artwork_file(project, &proxy_key(path)).ok()?;
    file.is_file().then(|| file.to_string_lossy().into_owned())
}

/// The proxy's size for a displayed `width` by `height`: the short side at
/// [`PROXY_SHORT_SIDE`], never upscaled, even on both axes.
fn proxy_size(width: u32, height: u32) -> (u32, u32) {
    let (short, long) = (width.min(height).max(1), width.max(height).max(1));
    let scale = (f64::from(PROXY_SHORT_SIDE) / f64::from(short))
        .min(f64::from(PROXY_LONG_SIDE) / f64::from(long))
        .min(1.0);
    let even = |side: u32| ((f64::from(side) * scale).round() as u32).max(2) & !1;
    (even(width), even(height))
}

/// Makes `path`'s proxy in `project` and returns where it is, or the one
/// already there. Written beside the final name and moved into place
/// whole, so a cancelled or crashed run never leaves a half file to be
/// served. Stops early, with an error, when `cancel` is raised. `progress`
/// is kept at how far along it is, in thousandths, for a bar to read.
pub fn make_proxy(
    path: &str,
    project: &str,
    cancel: &std::sync::atomic::AtomicBool,
    progress: &std::sync::atomic::AtomicU32,
) -> Result<String, String> {
    use puppetcat_core::time::FrameRate;
    use puppetcat_media::{EncodeOptions, Encoder, FrameSink};
    use std::sync::atomic::Ordering;

    if let Some(done) = existing_proxy(path, project) {
        return Ok(done);
    }
    let file = artwork_file(project, &proxy_key(path))?;
    let summary = probe(path)?;
    let video = summary
        .video
        .as_ref()
        .ok_or_else(|| format!("{path} has no picture to make a proxy of"))?;
    let (width, height) = proxy_size(video.width, video.height);
    let rate = if video.frame_rate > PROXY_MAX_FPS + 0.5 {
        FrameRate::THIRTY
    } else {
        puppetcat_media::probe(path)
            .ok()
            .and_then(|info| info.video.map(|video| video.frame_rate))
            .unwrap_or(FrameRate::THIRTY)
    };

    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let partial = file.with_extension("partial.mp4");
    let fps = if video.frame_rate > PROXY_MAX_FPS + 0.5 {
        PROXY_MAX_FPS
    } else {
        video.frame_rate
    };
    let total = (summary.duration.unwrap_or(0.0) * fps.max(1.0)).max(1.0);
    progress.store(0, Ordering::Relaxed);
    let result = (|| -> Result<(), String> {
        let options = DecodeOptions::default()
            .scaled_to(width, height)
            .at_rate(rate)
            .threaded();
        let mut decoder = Decoder::open(path, &options).map_err(describe)?;
        let mut encoder = Encoder::create(
            &partial,
            width,
            height,
            rate,
            &EncodeOptions {
                // Fast to make and, above all, fast to decode; a keyframe
                // every half second keeps a scrub's roll-forward short.
                preset: "veryfast".to_owned(),
                crf: 26,
                keyframe_interval: Some(15),
                ..EncodeOptions::default()
            },
        )
        .map_err(describe)?;
        let mut written = 0.0_f64;
        while let Some(frame) = decoder.next_frame().map_err(describe)? {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_owned());
            }
            encoder.write_frame(&frame).map_err(describe)?;
            written += 1.0;
            progress.store(
                ((written / total).min(1.0) * 1000.0) as u32,
                Ordering::Relaxed,
            );
        }
        encoder.finish().map_err(describe)?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            std::fs::rename(&partial, &file).map_err(|error| error.to_string())?;
            Ok(file.to_string_lossy().into_owned())
        }
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            Err(error)
        }
    }
}

/// The rate a retimed proxy is made at: the monitor's own pace, whatever
/// the clip's speed.
const RETIMED_FPS: i64 = 30;

/// One clip's timing, for a retimed proxy: everything that decides which
/// source instant each instant of the clip shows. The same numbers the
/// flattened timeline carries, so the editor and the preview can each
/// build one from what they hold and land on the same file.
#[derive(Clone, Debug, PartialEq)]
pub struct Retime {
    /// The clip's media file: what the key is made from.
    pub path: String,
    /// The file actually read - the media's own proxy where it has one,
    /// which is what makes this cheap - or `path` itself.
    pub read_from: String,
    /// The media's displayed width, which the proxy keeps the shape of.
    pub width: u32,
    /// The media's displayed height; see `width`.
    pub height: u32,
    /// Seconds into the source where the clip begins.
    pub source_start: f64,
    /// Seconds of timeline the clip covers.
    pub duration: f64,
    /// The clip's constant rate, 1 being normal.
    pub speed: f64,
    /// The clip's ramp as `(at, speed)` points; empty for `speed`.
    pub speed_curve: Vec<(f64, f64)>,
    /// Played backwards.
    pub reverse: bool,
}

impl Retime {
    /// Whether a clip with this timing is worth a retimed proxy: it runs
    /// faster than half again, ramps, or plays backwards, and reading it as
    /// it plays means decoding more than heavy footage would at 1x.
    pub fn wanted(&self, frame_rate: f64) -> bool {
        let peak = self
            .speed_curve
            .iter()
            .map(|&(_, speed)| speed)
            .fold(self.speed, f64::max);
        let retimed = self.speed > 1.5 || !self.speed_curve.is_empty() || self.reverse;
        retimed && self.duration > 0.0 && heavy(self.width, self.height, frame_rate * peak.max(1.0))
    }

    /// The cache name: the file's identity, as for its proxy, and every
    /// number that moves a frame. Any change to them is a different file,
    /// so a stale one is never served for a clip that was retimed since.
    pub fn key(&self) -> String {
        let mut bytes = proxy_key(&self.path).into_bytes();
        for value in [self.source_start, self.duration, self.speed] {
            bytes.extend(value.to_bits().to_le_bytes());
        }
        for &(at, speed) in &self.speed_curve {
            bytes.extend(at.to_bits().to_le_bytes());
            bytes.extend(speed.to_bits().to_le_bytes());
        }
        bytes.push(u8::from(self.reverse));
        format!("{:016x}-r{PROXY_SHORT_SIDE}.mp4", fnv1a(&bytes))
    }

    /// The timing alone, as a string, with no trip to the disk: what the
    /// preview matches a flattened clip against on every frame. See
    /// [`timing_id`].
    pub fn timing(&self) -> String {
        timing_id(
            &self.path,
            self.source_start,
            self.duration,
            self.speed,
            &self.speed_curve,
            self.reverse,
        )
    }

    /// How long the proxy runs, in seconds: whole frames covering the clip.
    pub fn proxy_duration(&self) -> f64 {
        (self.duration * RETIMED_FPS as f64).ceil() / RETIMED_FPS as f64
    }
}

/// A clip's media and timing as one exact string: the numbers' bits, so
/// two clips match only when every frame they show is the same.
pub fn timing_id(
    path: &str,
    source_start: f64,
    duration: f64,
    speed: f64,
    speed_curve: &[(f64, f64)],
    reverse: bool,
) -> String {
    use std::fmt::Write;
    let mut id = format!(
        "{path}\0{:x}:{:x}:{:x}:{}",
        source_start.to_bits(),
        duration.to_bits(),
        speed.to_bits(),
        u8::from(reverse)
    );
    for &(at, speed) in speed_curve {
        let _ = write!(id, ":{:x}/{:x}", at.to_bits(), speed.to_bits());
    }
    id
}

/// This timing's finished proxy in `project`, if one has been made.
pub fn existing_retimed(retime: &Retime, project: &str) -> Option<String> {
    let file = artwork_file(project, &retime.key()).ok()?;
    file.is_file().then(|| file.to_string_lossy().into_owned())
}

/// Makes a retimed proxy: the clip's picture as it plays, speed, ramp and
/// direction already applied, at [`RETIMED_FPS`]. Frame `k` is the source
/// at the instant the clip shows at `k / RETIMED_FPS` into it, worked out by
/// the engine's own [`puppetcat_core::Clip::source_time_at`], so the proxy
/// read at 1x from 0 shows what the clip would - at the cost of one small
/// sequential decode instead of several of the source's frames per frame.
/// Written and cancelled like [`make_proxy`].
pub fn make_retimed(
    retime: &Retime,
    project: &str,
    cancel: &std::sync::atomic::AtomicBool,
    progress: &std::sync::atomic::AtomicU32,
) -> Result<String, String> {
    use puppetcat_core::time::{FrameRate, Rational};
    use puppetcat_core::timeline::{Clip, MediaRef};
    use puppetcat_media::{EncodeOptions, Encoder, FrameSink, ReaderPool};
    use std::sync::atomic::Ordering;

    if let Some(done) = existing_retimed(retime, project) {
        return Ok(done);
    }
    let file = artwork_file(project, &retime.key())?;
    let (width, height) = proxy_size(retime.width, retime.height);
    let frames = (retime.duration * RETIMED_FPS as f64).ceil().max(1.0) as i64;
    let duration = Rational::new(frames, RETIMED_FPS);

    // The engine's clip, set up the way the preview sets up the original.
    let mut clip = Clip::new(MediaRef::new(&retime.path), Rational::ZERO, duration);
    clip.source_start = Rational::approximate(retime.source_start).unwrap_or(Rational::ZERO);
    clip.speed = Rational::approximate(puppetcat_media::audio::clamp_speed(retime.speed))
        .unwrap_or(Rational::ONE);
    clip.retime = puppetcat_core::SpeedCurve::new(&retime.speed_curve);
    clip.reverse = retime.reverse;

    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let partial = file.with_extension("partial.mp4");
    progress.store(0, Ordering::Relaxed);
    let result = (|| -> Result<(), String> {
        let pool = ReaderPool::new(64 * 1024 * 1024, 2);
        let mut encoder = Encoder::create(
            &partial,
            width,
            height,
            FrameRate::THIRTY,
            &EncodeOptions {
                preset: "veryfast".to_owned(),
                crf: 26,
                keyframe_interval: Some(15),
                ..EncodeOptions::default()
            },
        )
        .map_err(describe)?;
        let source = Path::new(&retime.read_from);
        let mut last = None;
        for frame in 0..frames {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_owned());
            }
            let at = Rational::new(frame, RETIMED_FPS);
            let picture = match clip.source_time_at(at) {
                Some(time) => match pool.frame_at(source, time, width, height, false, None, None) {
                    Ok(picture) => Some(picture),
                    // Past the file's last frame: hold the one before.
                    Err(_) => last.clone(),
                },
                None => last.clone(),
            };
            let Some(picture) = picture else {
                return Err(format!(
                    "{} has no picture at the clip's start",
                    retime.read_from
                ));
            };
            encoder.write_frame(&picture).map_err(describe)?;
            last = Some(picture);
            progress.store(
                ((frame + 1) as f64 / frames as f64 * 1000.0) as u32,
                Ordering::Relaxed,
            );
        }
        encoder.finish().map_err(describe)?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            std::fs::rename(&partial, &file).map_err(|error| error.to_string())?;
            Ok(file.to_string_lossy().into_owned())
        }
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            Err(error)
        }
    }
}

/// The cache filename for one file's peaks.
///
/// FNV-1a 64 over the path, like the audio cache's `decode_key` and for the
/// same reason: these keys name files that outlive the process, and
/// `DefaultHasher` is free to change between Rust releases. The bucket rate
/// rides in the name so a resolution change regenerates instead of serving
/// yesterday's shape.
fn peaks_key(path: &str) -> String {
    format!(
        "{:016x}-b{PEAKS_BUCKETS_PER_SECOND}.peaks",
        fnv1a(path.as_bytes())
    )
}

/// FNV-1a 64, for cache keys that must survive toolchain upgrades.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Where one artwork file lives inside a project's cache.
///
/// The cache sits in the project folder so it travels with the project and
/// vanishes with it. The key is confined to a single flat filename - anything
/// that could walk out of the folder is refused rather than sanitised,
/// because the only caller is our own window and a strange key is a bug.
pub fn artwork_file(project: &str, key: &str) -> Result<PathBuf, String> {
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        || key.starts_with('.')
    {
        return Err(format!("refusing artwork key {key:?}"));
    }
    let root = Path::new(project);
    // A real project, not merely a directory: the manifest is what makes a
    // folder ours to write a `cache/` into.
    if !projects::is_project(root) {
        return Err(format!("{project} is not a project folder"));
    }
    Ok(root.join("cache").join(key))
}

/// Returns one cached artwork file, or an error the caller treats as a miss.
pub fn read_artwork(project: &str, key: &str) -> Result<Vec<u8>, String> {
    let file = artwork_file(project, key)?;
    std::fs::read(&file).map_err(|error| format!("no cached artwork {key}: {error}"))
}

/// Stores one artwork file in the project's cache. Best-effort in spirit: a
/// failed write only means regenerating next launch.
pub fn write_artwork(project: &str, key: &str, bytes: &[u8]) -> Result<(), String> {
    let file = artwork_file(project, key)?;
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    std::fs::write(&file, bytes).map_err(|error| format!("could not write {key}: {error}"))
}

/// Renders a strip of evenly spaced frames from a video as one picture.
///
/// One image rather than N, because the timeline draws the frames as slices
/// of a single texture - that is one texture upload instead of twenty-four.
/// Each frame is sought directly, so the cost is `count` seeks, not a decode
/// of the whole file. If the container reports no duration there is nothing
/// to space frames across, so this refuses rather than guessing.
pub fn filmstrip(path: &str, count: u32, height: u32) -> Result<Frame, String> {
    let count = count.clamp(1, 60);
    let height = height.clamp(16, 240);

    let info = puppetcat_media::probe(path).map_err(describe)?;
    let video = info.require_video().map_err(describe)?;
    let duration = info
        .duration
        .map(|duration| duration.as_f64())
        .filter(|seconds| *seconds > 0.0)
        .ok_or_else(|| format!("{path} reports no duration"))?;
    // Aspect-correct and even, which is what the scaler is happiest with.
    let width = ((f64::from(height) * f64::from(video.width) / f64::from(video.height)).round()
        as u32)
        .max(2)
        & !1;

    let mut decoder = Decoder::open(path, &DecodeOptions::default().scaled_to(width, height))
        .map_err(describe)?;
    let mut strip = Frame::black(width * count, height);
    let mut last: Option<Frame> = None;
    for index in 0..count {
        // Sample the middle of each slice, so the first frame is not always
        // the file's own first (often black) frame.
        let at = duration * (f64::from(index) + 0.5) / f64::from(count);
        let time = Rational::approximate(at).unwrap_or(Rational::ZERO);
        let frame = match decoder.seek(time).and_then(|()| decoder.next_frame()) {
            Ok(Some(frame)) => Some(frame),
            // Past the last frame, or a stretch that will not decode: repeat
            // the last picture rather than leaving a hole.
            _ => None,
        };
        let frame = frame.or_else(|| last.take());
        if let Some(frame) = &frame {
            strip.blit(frame, index * width, 0);
        }
        last = frame;
    }
    Ok(strip)
}

/// A small poster frame for one project, as a JPEG, for the launch screen's
/// recents.
///
/// Grabbed from the earliest visible clip of the project's active timeline
/// and cached as `cache/preview.jpg` in the project folder; the cache is
/// fresh as long as it is newer than the manifest, so an edited project gets
/// a new poster on its next appearance and an untouched one costs a stat.
pub fn poster_frame(project: &str) -> Result<Vec<u8>, String> {
    let root = Path::new(project);
    let manifest = projects::manifest_path(root);
    let cached = root.join("cache").join("preview.jpg");

    let fresh = match (std::fs::metadata(&cached), std::fs::metadata(&manifest)) {
        (Ok(cache), Ok(source)) => match (cache.modified(), source.modified()) {
            (Ok(cache), Ok(source)) => cache >= source,
            _ => false,
        },
        _ => false,
    };
    if fresh && let Ok(bytes) = std::fs::read(&cached) {
        return Ok(bytes);
    }

    let (media_path, source_start, is_still) = poster_source(project)?;
    let frame = still_at(&media_path, if is_still { 0.0 } else { source_start }, 480)?;
    let bytes = puppetcat_media::jpeg(&frame, 4).map_err(describe)?;

    // Best effort: a failed cache write only means regenerating next launch.
    if let Some(parent) = cached.parent() {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::write(&cached, &bytes);
    }
    Ok(bytes)
}

/// Which frame of which file is a project's poster: the earliest clip with
/// a picture on the active timeline - exactly the frame the user last saw
/// open.
fn poster_source(project: &str) -> Result<(String, f64, bool), String> {
    let manifest = projects::manifest_path(Path::new(project));
    let text = std::fs::read_to_string(&manifest)
        .map_err(|error| format!("could not read {}: {error}", manifest.display()))?;
    let document: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| format!("not a project: {error}"))?;

    // Typed access through the engine's own reader, not hand-parsed JSON -
    // a schema change breaks this at compile time now, not silently at the
    // next launch screen.
    let Some(project) = puppetcat_project::from_document(&document) else {
        return Err("the project has no timeline to preview".to_owned());
    };
    let timeline = project
        .timelines
        .iter()
        .find(|timeline| timeline.id == project.active_timeline_id)
        .or_else(|| project.timelines.first());
    let Some(timeline) = timeline else {
        return Err("the project has no timeline to preview".to_owned());
    };

    use puppetcat_project::model::ClipKind;
    let mut poster: Option<(f64, String, f64, bool)> = None;
    for clip in &timeline.clips {
        if clip.kind != ClipKind::Video && clip.kind != ClipKind::Image {
            continue;
        }
        if poster
            .as_ref()
            .is_some_and(|(best, ..)| *best <= clip.start)
        {
            continue;
        }
        let Some(media) = project.media.iter().find(|item| item.id == clip.media_id) else {
            continue;
        };
        poster = Some((
            clip.start,
            media.path.clone(),
            clip.source_start,
            clip.kind == ClipKind::Image,
        ));
    }
    poster
        .map(|(_, path, source_start, still)| (path, source_start, still))
        .ok_or_else(|| "nothing on the timeline to preview".to_owned())
}

/// One frame of `path` at `seconds`, scaled to `width` across with the
/// height following the picture's shape.
pub fn still_at(path: &str, seconds: f64, width: u32) -> Result<Frame, String> {
    let info = puppetcat_media::probe(path).map_err(describe)?;
    let video = info.require_video().map_err(describe)?;
    let height = ((f64::from(width) * f64::from(video.height) / f64::from(video.width)).round()
        as u32)
        .max(2)
        & !1;
    let mut options = DecodeOptions::default().scaled_to(width, height);
    if seconds > 0.0 {
        options = options.starting_at(Rational::approximate(seconds).unwrap_or(Rational::ZERO));
    }
    let mut decoder = Decoder::open(path, &options).map_err(describe)?;
    match decoder.next_frame().map_err(describe)? {
        Some(frame) => Ok(frame),
        // Past the end: the file's first frame beats nothing.
        None => {
            decoder.seek(Rational::ZERO).map_err(describe)?;
            decoder
                .next_frame()
                .map_err(describe)?
                .ok_or_else(|| format!("no frame to show for {path}"))
        }
    }
}

/// Flattens an error and its causes into one line.
///
/// `Display` on a `thiserror` enum prints only the outermost message, and the
/// useful half - what FFmpeg or the OS actually said - is in the source chain.
pub fn describe(error: puppetcat_media::Error) -> String {
    use std::error::Error;

    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(current) = cause {
        message.push_str(&format!(": {current}"));
        cause = current.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artwork_keys_cannot_leave_the_cache() {
        let scratch =
            std::env::temp_dir().join(format!("puppetcat-artwork-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        let project = scratch.to_string_lossy().into_owned();

        // Not a project yet: refused however good the key.
        assert!(artwork_file(&project, "ok.jpg").is_err());
        std::fs::write(scratch.join("puppetcat.json"), b"{}").expect("writes");
        assert!(artwork_file(&project, "ok.jpg").is_ok());
        for bad in ["", "../x", ".hidden", "a/b", "a\\b"] {
            assert!(
                artwork_file(&project, bad).is_err(),
                "{bad:?} must be refused"
            );
        }

        write_artwork(&project, "poster.jpg", b"jpeg").expect("writes");
        assert_eq!(
            read_artwork(&project, "poster.jpg").expect("reads"),
            b"jpeg"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn one_frame_is_a_still_and_two_are_an_animation() {
        assert!(at_most_one_frame(None, 25.0));
        // image2's JPEG: one frame at 25 fps.
        assert!(at_most_one_frame(Some(0.04), 25.0));
        assert!(!at_most_one_frame(Some(0.08), 25.0));
        assert!(!at_most_one_frame(Some(2.0), 10.0));
        assert!(!at_most_one_frame(Some(0.04), 0.0));
    }

    #[test]
    fn a_jpeg_imports_as_an_image() {
        use puppetcat_project::model::MediaKind;

        let path =
            std::env::temp_dir().join(format!("puppetcat-still-test-{}.jpg", std::process::id()));
        let mut frame = Frame::black(64, 48);
        frame.fill([200, 40, 40, 255]);
        let bytes = puppetcat_media::jpeg(&frame, 90).expect("encodes");
        std::fs::write(&path, bytes).expect("writes");

        let summary = probe(&path.to_string_lossy()).expect("probes");
        let _ = std::fs::remove_file(&path);
        assert_eq!(summary.kind, MediaKind::Image, "{summary:?}");
    }

    #[test]
    fn a_proxy_shows_the_same_picture_at_the_same_instant() {
        use puppetcat_core::time::FrameRate;
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink, ReaderPool};
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        let scratch =
            std::env::temp_dir().join(format!("puppetcat-proxy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        std::fs::write(scratch.join("puppetcat.json"), b"{}").expect("a project");
        let project = scratch.to_string_lossy().into_owned();

        // Heavier than 720p30, and a different red every frame, so a proxy
        // that slipped a frame against its original would show it.
        let film = scratch.join("film.mp4");
        let rate = FrameRate::new(Rational::from_int(60));
        let mut encoder =
            Encoder::create(&film, 1280, 960, rate, &EncodeOptions::default()).expect("encodes");
        for index in 0..120u32 {
            let mut frame = Frame::black(1280, 960);
            frame.fill([(index * 2) as u8, 40, 200, 255]);
            encoder.write_frame(&frame).expect("writes");
        }
        encoder.finish().expect("finishes");
        let film = film.to_string_lossy().into_owned();

        let summary = probe(&film).expect("probes");
        assert!(needs_proxy(&summary), "1280x960 at 60 fps wants a proxy");
        assert_eq!(existing_proxy(&film, &project), None);

        let progress = AtomicU32::new(0);
        let made =
            make_proxy(&film, &project, &AtomicBool::new(false), &progress).expect("a proxy");
        assert!(progress.load(Ordering::Relaxed) >= 990, "the bar ends full");
        assert_eq!(
            existing_proxy(&film, &project).as_deref(),
            Some(made.as_str())
        );
        let small = probe(&made).expect("probes the proxy");
        let video = small.video.as_ref().expect("a picture");
        assert_eq!((video.width, video.height), (720, 540));
        assert!(
            (video.frame_rate - 30.0).abs() < 0.01,
            "proxy at {} fps",
            video.frame_rate
        );
        assert!(!needs_proxy(&small), "a proxy never wants one of its own");

        let pool = ReaderPool::new(64 * 1024 * 1024, 4);
        for seconds in [0.0, 0.5, 1.0, 1.5, 1.9] {
            let time = Rational::approximate(seconds).unwrap();
            let red = |path: &str| {
                let frame = pool
                    .frame_at(Path::new(path), time, 64, 48, false, None, None)
                    .expect("a frame");
                frame.pixel(32, 24).expect("in range")[0]
            };
            let (original, proxy) = (red(&film), red(&made));
            assert!(
                original.abs_diff(proxy) <= 8,
                "at {seconds}s the original shows red {original}, the proxy {proxy}"
            );
        }

        // A retimed proxy, read from the proxy, shows at 1x what the clip
        // shows at 3x: frame k is the source at 0.2 + 3k/30 seconds.
        let retime = Retime {
            path: film.clone(),
            read_from: made.clone(),
            width: 1280,
            height: 960,
            source_start: 0.2,
            duration: 0.5,
            speed: 3.0,
            speed_curve: Vec::new(),
            reverse: false,
        };
        assert!(retime.wanted(60.0), "3x of 1280x960 at 60 fps is heavy");
        let quicker = make_retimed(&retime, &project, &AtomicBool::new(false), &progress)
            .expect("a retimed proxy");
        assert_eq!(
            existing_retimed(&retime, &project).as_deref(),
            Some(quicker.as_str())
        );
        let fast = probe(&quicker).expect("probes it");
        let video = fast.video.as_ref().expect("a picture");
        assert!(
            (video.frame_rate - 30.0).abs() < 0.01,
            "retimed at {} fps",
            video.frame_rate
        );
        assert!(
            (fast.duration.unwrap_or(0.0) - 0.5).abs() < 0.05,
            "{fast:?}"
        );
        for frame in 0..15 {
            let red = |path: &str, at: Rational| {
                pool.frame_at(Path::new(path), at, 64, 48, false, None, None)
                    .expect("a frame")
                    .pixel(32, 24)
                    .expect("in range")[0]
            };
            // Exact instants: a float's 1/30 lands a hair before the frame.
            let shown = red(&quicker, Rational::new(i64::from(frame), 30));
            let wanted = red(&film, Rational::new(6 + 3 * i64::from(frame), 30));
            assert!(
                shown.abs_diff(wanted) <= 10,
                "frame {frame}: the retimed proxy shows red {shown}, the clip {wanted}"
            );
        }
        // Retimed again, it is a different file.
        let slower = Retime {
            speed: 2.0,
            ..retime.clone()
        };
        assert_ne!(slower.key(), retime.key());
        assert_eq!(existing_retimed(&slower, &project), None);

        // A cancelled run leaves nothing behind to be served.
        let other = scratch.join("other.mp4");
        std::fs::copy(&film, &other).expect("copies");
        let other = other.to_string_lossy().into_owned();
        assert!(make_proxy(&other, &project, &AtomicBool::new(true), &progress).is_err());
        assert_eq!(existing_proxy(&other, &project), None);
        assert!(make_retimed(&slower, &project, &AtomicBool::new(true), &progress).is_err());
        assert_eq!(existing_retimed(&slower, &project), None);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn cache_keys_are_stable() {
        // Pinned: a changed hash would orphan every project's caches.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(
            peaks_key("/a.mp4"),
            format!("{:016x}-b200.peaks", fnv1a(b"/a.mp4"))
        );
    }

    #[test]
    fn a_filmstrip_of_a_synthetic_video_has_the_asked_for_shape() {
        use puppetcat_core::time::FrameRate;
        use puppetcat_media::{EncodeOptions, Encoder, FrameSink};

        let path = std::env::temp_dir().join(format!(
            "puppetcat-filmstrip-test-{}.mp4",
            std::process::id()
        ));
        let mut encoder =
            Encoder::create(&path, 64, 32, FrameRate::THIRTY, &EncodeOptions::default())
                .expect("encodes");
        for index in 0..60u32 {
            let mut frame = Frame::black(64, 32);
            frame.fill([(index * 4).min(255) as u8, 60, 60, 255]);
            encoder.write_frame(&frame).expect("writes");
        }
        encoder.finish().expect("finishes");

        let strip = filmstrip(&path.to_string_lossy(), 4, 32).expect("strips");
        assert_eq!((strip.width(), strip.height()), (4 * 64, 32));
        // Later slices come from later in the file: the red ramps up.
        let first = strip.pixel(32, 16).expect("in bounds")[0];
        let last = strip.pixel(3 * 64 + 32, 16).expect("in bounds")[0];
        assert!(
            last > first,
            "strip is not in time order: {first} then {last}"
        );

        let poster = still_at(&path.to_string_lossy(), 1.0, 32).expect("still");
        assert_eq!(poster.width(), 32);
        let _ = std::fs::remove_file(&path);
    }
}
