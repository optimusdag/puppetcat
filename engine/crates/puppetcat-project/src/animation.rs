// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! Animation presets: the named ways a clip comes in, goes out, or moves
//! for its whole length, as keys the engine can play.
//!
//! The document stores a name and a length per slot, not keys: a preset
//! re-materialises for the clip's current length every time it is asked
//! for, so trimming a clip keeps its half-second fade a half-second. The
//! shapes are relative to the clip's own placement (see the engine's
//! `animate` module), so a preset never has to know where the clip sits.
//!
//! A Combo plays *during* the clip. A looping one (a pulse, a shake)
//! repeats at its own tempo - its length is one cycle, rounded so a whole
//! number of cycles fills the clip and it ends where it began - and a
//! whole-clip one (a slow zoom, a pan) runs once from end to end. It
//! layers over the In and Out shapes rather than replacing them: factors
//! multiply and offsets add, so a clip can zoom in, pulse, and fade out.

use puppetcat_core::animate::{Animation, Ease, Key, Track};

use crate::model::{AnimationSlot, Clip, ClipAnimation};

/// One shape: what it is called, and its keys over the slot as `(property,
/// at-within-slot, value, ease)`.
struct Shape {
    name: &'static str,
    keys: &'static [(Prop, f64, f64, Ease)],
    /// For a Combo: the seconds one cycle takes by default, when the shape
    /// loops; `None` runs it once over the whole clip. Unused by In and Out.
    cycle: Option<f64>,
}

#[derive(Clone, Copy)]
enum Prop {
    Scale,
    X,
    Y,
    Rotation,
    Opacity,
}

use Prop::{Opacity, Rotation, Scale, X, Y};

/// The In shapes, in the order a menu lists them.
const IN: &[Shape] = &[
    Shape {
        name: "Fade",
        keys: &[
            (Opacity, 0.0, 0.0, Ease::Linear),
            (Opacity, 1.0, 1.0, Ease::Out),
        ],
        cycle: None,
    },
    Shape {
        name: "Zoom In",
        keys: &[
            (Scale, 0.0, 0.5, Ease::Linear),
            (Scale, 1.0, 1.0, Ease::Out),
            (Opacity, 0.0, 0.0, Ease::Linear),
            (Opacity, 1.0, 1.0, Ease::Out),
        ],
        cycle: None,
    },
    Shape {
        name: "Zoom Out",
        keys: &[
            (Scale, 0.0, 1.6, Ease::Linear),
            (Scale, 1.0, 1.0, Ease::Out),
            (Opacity, 0.0, 0.0, Ease::Linear),
            (Opacity, 1.0, 1.0, Ease::Out),
        ],
        cycle: None,
    },
    Shape {
        name: "Slide Up",
        keys: &[(Y, 0.0, 0.6, Ease::Linear), (Y, 1.0, 0.0, Ease::Out)],
        cycle: None,
    },
    Shape {
        name: "Slide Down",
        keys: &[(Y, 0.0, -0.6, Ease::Linear), (Y, 1.0, 0.0, Ease::Out)],
        cycle: None,
    },
    Shape {
        name: "Slide Left",
        keys: &[(X, 0.0, 0.6, Ease::Linear), (X, 1.0, 0.0, Ease::Out)],
        cycle: None,
    },
    Shape {
        name: "Slide Right",
        keys: &[(X, 0.0, -0.6, Ease::Linear), (X, 1.0, 0.0, Ease::Out)],
        cycle: None,
    },
    Shape {
        name: "Spin",
        keys: &[
            (Rotation, 0.0, -180.0, Ease::Linear),
            (Rotation, 1.0, 0.0, Ease::Out),
            (Scale, 0.0, 0.3, Ease::Linear),
            (Scale, 1.0, 1.0, Ease::Out),
            (Opacity, 0.0, 0.0, Ease::Linear),
            (Opacity, 1.0, 1.0, Ease::Out),
        ],
        cycle: None,
    },
];

/// The Out shapes: the In shapes run backwards, and eased in rather than
/// out, which is what leaving looks like.
const OUT: &[Shape] = &[
    Shape {
        name: "Fade",
        keys: &[
            (Opacity, 0.0, 1.0, Ease::Linear),
            (Opacity, 1.0, 0.0, Ease::In),
        ],
        cycle: None,
    },
    Shape {
        name: "Zoom In",
        keys: &[
            (Scale, 0.0, 1.0, Ease::Linear),
            (Scale, 1.0, 1.6, Ease::In),
            (Opacity, 0.0, 1.0, Ease::Linear),
            (Opacity, 1.0, 0.0, Ease::In),
        ],
        cycle: None,
    },
    Shape {
        name: "Zoom Out",
        keys: &[
            (Scale, 0.0, 1.0, Ease::Linear),
            (Scale, 1.0, 0.5, Ease::In),
            (Opacity, 0.0, 1.0, Ease::Linear),
            (Opacity, 1.0, 0.0, Ease::In),
        ],
        cycle: None,
    },
    Shape {
        name: "Slide Up",
        keys: &[(Y, 0.0, 0.0, Ease::Linear), (Y, 1.0, -0.6, Ease::In)],
        cycle: None,
    },
    Shape {
        name: "Slide Down",
        keys: &[(Y, 0.0, 0.0, Ease::Linear), (Y, 1.0, 0.6, Ease::In)],
        cycle: None,
    },
    Shape {
        name: "Slide Left",
        keys: &[(X, 0.0, 0.0, Ease::Linear), (X, 1.0, -0.6, Ease::In)],
        cycle: None,
    },
    Shape {
        name: "Slide Right",
        keys: &[(X, 0.0, 0.0, Ease::Linear), (X, 1.0, 0.6, Ease::In)],
        cycle: None,
    },
    Shape {
        name: "Spin",
        keys: &[
            (Rotation, 0.0, 0.0, Ease::Linear),
            (Rotation, 1.0, 180.0, Ease::In),
            (Scale, 0.0, 1.0, Ease::Linear),
            (Scale, 1.0, 0.3, Ease::In),
            (Opacity, 0.0, 1.0, Ease::Linear),
            (Opacity, 1.0, 0.0, Ease::In),
        ],
        cycle: None,
    },
];

/// The Combo shapes, during the clip. The first five keep the names saved
/// projects use; their stored length is the clip's, which is one cycle over
/// the whole clip - exactly how they played before they looped.
const COMBO: &[Shape] = &[
    Shape {
        name: "Pulse",
        keys: &[
            (Scale, 0.0, 1.0, Ease::Linear),
            (Scale, 0.5, 1.08, Ease::InOut),
            (Scale, 1.0, 1.0, Ease::InOut),
        ],
        cycle: Some(1.0),
    },
    Shape {
        name: "Shake",
        keys: &[
            (X, 0.0, 0.0, Ease::Linear),
            (X, 0.25, 0.02, Ease::Linear),
            (X, 0.75, -0.02, Ease::Linear),
            (X, 1.0, 0.0, Ease::Linear),
        ],
        cycle: Some(0.2),
    },
    Shape {
        name: "Spin",
        keys: &[
            (Rotation, 0.0, 0.0, Ease::Linear),
            (Rotation, 1.0, 360.0, Ease::Linear),
        ],
        cycle: Some(3.0),
    },
    Shape {
        name: "Bounce",
        keys: &[
            (Y, 0.0, 0.0, Ease::Linear),
            (Y, 0.5, -0.05, Ease::Out),
            (Y, 1.0, 0.0, Ease::In),
        ],
        cycle: Some(0.8),
    },
    Shape {
        name: "Drift",
        keys: &[
            (Scale, 0.0, 1.0, Ease::Linear),
            (Scale, 1.0, 1.12, Ease::Linear),
        ],
        cycle: None,
    },
    Shape {
        name: "Sway",
        keys: &[
            (Rotation, 0.0, 0.0, Ease::Linear),
            (Rotation, 0.25, 3.0, Ease::Out),
            (Rotation, 0.5, 0.0, Ease::In),
            (Rotation, 0.75, -3.0, Ease::Out),
            (Rotation, 1.0, 0.0, Ease::In),
        ],
        cycle: Some(2.0),
    },
    Shape {
        name: "Float",
        keys: &[
            (Y, 0.0, 0.0, Ease::Linear),
            (Y, 0.5, -0.02, Ease::InOut),
            (Y, 1.0, 0.0, Ease::InOut),
        ],
        cycle: Some(3.0),
    },
    // The slow moves of a still or a static shot, held in scale enough that
    // the edges never come into frame.
    Shape {
        name: "Pull Back",
        keys: &[
            (Scale, 0.0, 1.12, Ease::Linear),
            (Scale, 1.0, 1.0, Ease::Linear),
        ],
        cycle: None,
    },
    Shape {
        name: "Pan Left",
        keys: &[
            (Scale, 0.0, 1.1, Ease::Linear),
            (Scale, 1.0, 1.1, Ease::Linear),
            (X, 0.0, 0.04, Ease::Linear),
            (X, 1.0, -0.04, Ease::InOut),
        ],
        cycle: None,
    },
    Shape {
        name: "Pan Right",
        keys: &[
            (Scale, 0.0, 1.1, Ease::Linear),
            (Scale, 1.0, 1.1, Ease::Linear),
            (X, 0.0, -0.04, Ease::Linear),
            (X, 1.0, 0.04, Ease::InOut),
        ],
        cycle: None,
    },
];

/// How long one cycle of a looping Combo shape takes by default, in
/// seconds; `None` for a shape that runs once over the whole clip, or a
/// name the Combo slot does not know.
pub fn combo_cycle(name: &str) -> Option<f64> {
    COMBO
        .iter()
        .find(|shape| shape.name == name)
        .and_then(|shape| shape.cycle)
}

/// The most cycles a looping Combo lays over one clip: past this the keys
/// cost more than the motion is worth, and the cycle stretches instead.
const MAX_CYCLES: usize = 2000;

/// Samples per second where a Combo and an In or Out move the same
/// property and have to be combined into one track. A shape is smooth at
/// this rate; the keys still land exactly where either side put one.
const MERGE_RATE: f64 = 60.0;

fn shapes(slot: AnimationSlot) -> &'static [Shape] {
    match slot {
        AnimationSlot::In => IN,
        AnimationSlot::Out => OUT,
        AnimationSlot::Combo => COMBO,
    }
}

/// The names a slot offers, in menu order.
pub fn names(slot: AnimationSlot) -> Vec<&'static str> {
    shapes(slot).iter().map(|shape| shape.name).collect()
}

/// Where a name sits in its slot's menu, or None for a name the slot does
/// not know.
pub fn index_of(slot: AnimationSlot, name: &str) -> Option<usize> {
    shapes(slot).iter().position(|shape| shape.name == name)
}

/// The engine's keys for everything set on `clip`, over its current
/// length, or None when nothing is set. In and Out keys are placed over
/// their slot's seconds at the head and tail; a Combo runs the whole clip,
/// cycle after cycle when it loops, layered over them. A slot longer than
/// the clip is squeezed to it, and a head and tail that would overlap share
/// the clip in half.
pub fn animation_of(clip: &Clip) -> Option<Animation> {
    let duration = clip.duration.max(1e-6);
    let mut ends: [Vec<Key>; 5] = Default::default();
    let mut combo: [Vec<Key>; 5] = Default::default();

    let lay = |slot: AnimationSlot,
               set: &Option<ClipAnimation>,
               other: &Option<ClipAnimation>,
               tracks: &mut [Vec<Key>; 5]| {
        let Some(set) = set else { return };
        let Some(shape) = shapes(slot).iter().find(|shape| shape.name == set.preset) else {
            return;
        };
        // The slot's share of the clip, as a fraction of its length.
        let mut span = (set.duration.max(0.05) / duration).min(1.0);
        if let Some(other) = other {
            let both = span + (other.duration.max(0.05) / duration).min(1.0);
            if both > 1.0 {
                span /= both;
            }
        }
        // Each pass of the shape, as (from, to) within the clip.
        let passes: Vec<(f64, f64)> = match slot {
            AnimationSlot::In => vec![(0.0, span)],
            AnimationSlot::Out => vec![(1.0 - span, 1.0)],
            AnimationSlot::Combo => match shape.cycle {
                None => vec![(0.0, 1.0)],
                Some(_) => {
                    // A whole number of cycles, so the motion ends where
                    // it began; at least one, however short the clip.
                    let cycles = (duration / set.duration.max(0.05))
                        .round()
                        .clamp(1.0, MAX_CYCLES as f64) as usize;
                    let step = 1.0 / cycles as f64;
                    (0..cycles)
                        .map(|cycle| (cycle as f64 * step, (cycle + 1) as f64 * step))
                        .collect()
                }
            },
        };
        for (from, to) in passes {
            for &(prop, at, value, ease) in shape.keys {
                tracks[prop as usize].push(Key {
                    at: from + (to - from) * at,
                    value,
                    ease,
                });
            }
        }
    };
    lay(
        AnimationSlot::In,
        &clip.animation_in,
        &clip.animation_out,
        &mut ends,
    );
    lay(
        AnimationSlot::Out,
        &clip.animation_out,
        &clip.animation_in,
        &mut ends,
    );
    lay(
        AnimationSlot::Combo,
        &clip.animation_combo,
        &None,
        &mut combo,
    );
    if ends.iter().chain(combo.iter()).all(Vec::is_empty) {
        return None;
    }

    let samples = ((duration * MERGE_RATE).ceil() as usize).clamp(2, 20_000);
    let mut tracks = std::array::from_fn::<Track, 5, _>(|_| Track::default());
    for (index, (end, over)) in ends.into_iter().zip(combo).enumerate() {
        tracks[index] = match (end.is_empty(), over.is_empty()) {
            (_, true) => Track::new(end),
            (true, false) => Track::new(over),
            (false, false) => {
                let (end, over) = (Track::new(end), Track::new(over));
                let (rest, combine): (f64, fn(f64, f64) -> f64) = match index {
                    // Scale and opacity are factors; the rest add.
                    0 | 4 => (1.0, |a, b| a * b),
                    _ => (0.0, |a, b| a + b),
                };
                let mut at: Vec<f64> = (0..=samples).map(|i| i as f64 / samples as f64).collect();
                at.extend(end.keys().iter().chain(over.keys()).map(|key| key.at));
                at.sort_by(f64::total_cmp);
                at.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
                Track::new(
                    at.into_iter()
                        .map(|x| Key {
                            at: x,
                            value: combine(end.value_at(x, rest), over.value_at(x, rest)),
                            ease: Ease::Linear,
                        })
                        .collect(),
                )
            }
        };
    }
    let [scale, x, y, rotation, opacity] = tracks;
    Some(Animation {
        scale,
        offset_x: x,
        offset_y: y,
        rotation,
        opacity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Editor};

    #[test]
    fn every_slot_names_its_shapes_and_finds_them_again() {
        for slot in [AnimationSlot::In, AnimationSlot::Out, AnimationSlot::Combo] {
            let names = names(slot);
            assert!(!names.is_empty());
            for (index, name) in names.iter().enumerate() {
                assert_eq!(index_of(slot, name), Some(index));
            }
            assert_eq!(index_of(slot, "Nothing"), None);
        }
    }

    #[test]
    fn a_fade_in_lands_over_its_seconds_at_the_head() {
        let mut editor = Editor::new();
        let id = editor
            .apply(Command::AddTextClip {
                track_id: None,
                start: 0.0,
                style: None,
                duration: Some(4.0),
                offset_y: None,
            })
            .unwrap()
            .created_id
            .unwrap();
        editor
            .apply(Command::SetClipAnimation {
                clip_id: id.clone(),
                slot: AnimationSlot::In,
                animation: Some(ClipAnimation {
                    preset: "Fade".to_owned(),
                    duration: 1.0,
                }),
            })
            .unwrap();
        let clip = editor.project().active().clip(&id).unwrap();
        let animation = animation_of(clip).expect("a fade is set");
        // A second of a four-second clip: the fade is done by a quarter.
        assert!((animation.opacity_at(1.0, 0.0) - 0.0).abs() < 1e-9);
        assert!(animation.opacity_at(1.0, 0.125) > 0.0 && animation.opacity_at(1.0, 0.125) < 1.0);
        assert!((animation.opacity_at(1.0, 0.25) - 1.0).abs() < 1e-9);
        assert!((animation.opacity_at(1.0, 0.9) - 1.0).abs() < 1e-9);
        assert_eq!(animation.transform_at(Default::default(), 0.1).scale, 1.0);
    }

    /// A clip `seconds` long with the given slots set.
    fn animated(seconds: f64, slots: &[(AnimationSlot, &str, f64)]) -> (Editor, String) {
        let mut editor = Editor::new();
        let id = editor
            .apply(Command::AddTextClip {
                track_id: None,
                start: 0.0,
                style: None,
                duration: Some(seconds),
                offset_y: None,
            })
            .unwrap()
            .created_id
            .unwrap();
        for &(slot, preset, duration) in slots {
            editor
                .apply(Command::SetClipAnimation {
                    clip_id: id.clone(),
                    slot,
                    animation: Some(ClipAnimation {
                        preset: preset.to_owned(),
                        duration,
                    }),
                })
                .unwrap();
        }
        (editor, id)
    }

    fn scale_at(animation: &Animation, x: f64) -> f64 {
        animation.transform_at(Default::default(), x).scale
    }

    #[test]
    fn a_looping_combo_keeps_its_tempo_on_a_long_clip() {
        // One-second pulses on a ten-second clip: ten of them, each back to
        // rest at its end and at full swell in its middle.
        let (editor, id) = animated(10.0, &[(AnimationSlot::Combo, "Pulse", 1.0)]);
        let animation = animation_of(editor.project().active().clip(&id).unwrap()).unwrap();
        for second in 0..10 {
            let start = second as f64 / 10.0;
            assert!(
                (scale_at(&animation, start) - 1.0).abs() < 1e-9,
                "rest at {second}s"
            );
            assert!(
                (scale_at(&animation, start + 0.05) - 1.08).abs() < 1e-9,
                "swell at {second}.5s"
            );
        }
        assert!(
            (scale_at(&animation, 1.0) - 1.0).abs() < 1e-9,
            "ends where it began"
        );
    }

    #[test]
    fn a_cycle_rounds_to_fill_the_clip_and_never_drops_below_one() {
        // 2.6 seconds of 1-second cycles is three slightly shorter ones.
        let (editor, id) = animated(2.6, &[(AnimationSlot::Combo, "Pulse", 1.0)]);
        let animation = animation_of(editor.project().active().clip(&id).unwrap()).unwrap();
        assert!((scale_at(&animation, 1.0 / 6.0) - 1.08).abs() < 1e-9);
        // A cycle longer than the clip still plays once.
        let (editor, id) = animated(0.5, &[(AnimationSlot::Combo, "Pulse", 4.0)]);
        let animation = animation_of(editor.project().active().clip(&id).unwrap()).unwrap();
        assert!((scale_at(&animation, 0.5) - 1.08).abs() < 1e-9);
    }

    #[test]
    fn a_combo_saved_with_the_clip_length_plays_once_as_it_always_did() {
        let (editor, id) = animated(6.0, &[(AnimationSlot::Combo, "Pulse", 6.0)]);
        let animation = animation_of(editor.project().active().clip(&id).unwrap()).unwrap();
        assert!((scale_at(&animation, 0.5) - 1.08).abs() < 1e-9);
        assert!((scale_at(&animation, 0.25) - 1.04).abs() < 1e-9);
    }

    #[test]
    fn a_whole_clip_move_ignores_the_cycle() {
        let (editor, id) = animated(8.0, &[(AnimationSlot::Combo, "Pan Left", 1.0)]);
        let animation = animation_of(editor.project().active().clip(&id).unwrap()).unwrap();
        let at = |x| animation.transform_at(Default::default(), x);
        assert!((at(0.0).offset_x - 0.04).abs() < 1e-9);
        assert!((at(1.0).offset_x + 0.04).abs() < 1e-9);
        assert!(
            (at(0.5).scale - 1.1).abs() < 1e-9,
            "held in so no edge shows"
        );
        assert_eq!(combo_cycle("Pan Left"), None);
        assert_eq!(combo_cycle("Pulse"), Some(1.0));
    }

    #[test]
    fn a_combo_layers_over_an_in_and_an_out() {
        // Zoom in over the first second, pulse throughout, fade out over
        // the last: all three move scale or opacity, and none may lose.
        let (editor, id) = animated(
            4.0,
            &[
                (AnimationSlot::In, "Zoom In", 1.0),
                (AnimationSlot::Out, "Fade", 1.0),
                (AnimationSlot::Combo, "Pulse", 1.0),
            ],
        );
        let animation = animation_of(editor.project().active().clip(&id).unwrap()).unwrap();
        // The head: the zoom's 0.5 at rest, the pulse at rest too.
        assert!((scale_at(&animation, 0.0) - 0.5).abs() < 1e-9);
        // The middle of the second pulse, after the zoom: the swell alone.
        assert!((scale_at(&animation, 0.375) - 1.08).abs() < 1e-3);
        // Inside the fade the pulse goes on.
        assert!((scale_at(&animation, 0.875) - 1.08).abs() < 1e-3);
        assert!(animation.opacity_at(1.0, 0.875) < 1.0);
        assert!((animation.opacity_at(1.0, 1.0)).abs() < 1e-6);
        // And the zoom still eases in, multiplied by the pulse's rise.
        let early = scale_at(&animation, 0.0625);
        assert!(early > 0.5 && early < 1.08, "{early}");
    }
}
