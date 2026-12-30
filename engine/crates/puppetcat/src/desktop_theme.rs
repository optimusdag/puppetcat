// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 PuppetCat contributors

//! The desktop's colour scheme, as the window's chrome (Linux).
//!
//! Settings > Appearance > System reads the desktop palette, maps it onto
//! the chrome tokens `ui/theme/system.slint` holds, and keeps them in step
//! when the scheme changes. The source is KDE's `kdeglobals`, which Plasma
//! (and SteamOS's desktop mode) keeps current; other desktops offer no
//! palette a non-GTK app can read, so they keep the built-in themes and the
//! picker does not offer "System".
//!
//! Only the chrome is mapped: the surface ladder, the hairlines, the text,
//! the accent, the destructive red and the timeline's lanes, ruler and grid.
//! Everything that names a thing (media kinds, clip ink, meters, playhead)
//! stays with the built-in palette that
//! matches the desktop's brightness, which is what `Theme.dark` is set to.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

use slint::{Color, ComponentHandle};

use crate::ui::{App, System, Theme};

/// One colour, 0..=255 per channel, kept in floats while it is mixed.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rgb(f64, f64, f64);

const BLACK: Rgb = Rgb(0.0, 0.0, 0.0);
const WHITE: Rgb = Rgb(255.0, 255.0, 255.0);

impl Rgb {
    /// Relative luminance (sRGB), 0..=1.
    fn lum(self) -> f64 {
        let ch = |v: f64| {
            let v = v / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(self.0) + 0.7152 * ch(self.1) + 0.0722 * ch(self.2)
    }

    /// WCAG contrast ratio, 1..=21.
    fn contrast(self, other: Rgb) -> f64 {
        let (a, b) = (self.lum(), other.lum());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// `self` moved `t` (0..=1) of the way towards `other`.
    fn mix(self, other: Rgb, t: f64) -> Rgb {
        Rgb(
            self.0 + (other.0 - self.0) * t,
            self.1 + (other.1 - self.1) * t,
            self.2 + (other.2 - self.2) * t,
        )
    }

    /// Sum of the channel differences: a cheap "are these the same colour".
    fn dist(self, other: Rgb) -> f64 {
        (self.0 - other.0).abs() + (self.1 - other.1).abs() + (self.2 - other.2).abs()
    }

    fn color(self) -> Color {
        self.alpha(255)
    }

    fn alpha(self, a: u8) -> Color {
        let c = |v: f64| v.round().clamp(0.0, 255.0) as u8;
        Color::from_argb_u8(a, c(self.0), c(self.1), c(self.2))
    }
}

/// What a desktop scheme names, before it is mapped.
#[derive(Debug, Default)]
struct Palette {
    window_bg: Option<Rgb>,
    view_bg: Option<Rgb>,
    button_bg: Option<Rgb>,
    fg: Option<Rgb>,
    fg_inactive: Option<Rgb>,
    accent: Option<Rgb>,
    on_selection: Option<Rgb>,
    negative: Option<Rgb>,
}

/// The chrome tokens of `System` in system.slint, mapped from a palette.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopTheme {
    /// Whether the scheme is dark, which picks the built-in palette for
    /// everything the scheme does not cover.
    pub dark: bool,
    page: Color,
    page_fg_muted: Color,
    well: Color,
    panel: Color,
    raised: Color,
    field: Color,
    field_hover: Color,
    field_active: Color,
    line: Color,
    line_strong: Color,
    fg: Color,
    fg_muted: Color,
    fg_dim: Color,
    accent: Color,
    accent_hover: Color,
    accent_soft: Color,
    on_accent: Color,
    danger: Color,
    danger_soft: Color,
    lane: Color,
    lane_alt: Color,
    ruler: Color,
    grid: Color,
}

/// The ladder the built-in palettes keep (see dark.slint's header), built
/// from the desktop's window colour: `page < well < panel < raised`, a field
/// a step off the panel, and the field's two answers to a pointer each a
/// step towards the text. Returns `None` when the scheme names no window
/// background or text colour.
fn map_palette(p: &Palette) -> Option<DesktopTheme> {
    let panel = p.window_bg?;
    let fg = p.fg?;
    let dark = panel.lum() < fg.lum();

    // A sunken well: the view background when the scheme makes it darker
    // than the window (Breeze Dark does), otherwise a step down from the
    // panel. Too small a step reads as no step at all.
    let well = match p.view_bg {
        Some(view) if view.lum() < panel.lum() && view.dist(panel) >= 10.0 => view,
        _ => panel.mix(BLACK, if dark { 0.3 } else { 0.08 }),
    };
    let page = well.mix(BLACK, if dark { 0.5 } else { 0.06 });
    let raised = panel.mix(WHITE, if dark { 0.06 } else { 0.6 });
    // Many schemes paint buttons the window colour; a field that is the
    // panel reads as a hole, not as a control.
    let field = match p.button_bg {
        Some(button) if button.dist(panel) >= 10.0 => button,
        _ if dark => panel.mix(WHITE, 0.1),
        _ => panel.mix(BLACK, 0.03),
    };
    // The timeline's floor, placed between the well, the panel and the page
    // the way both built-in palettes place it: the lanes a well the clips
    // sit in, banded so a stack stays countable, and the ruler under both.
    let (lane, lane_alt, ruler) = if dark {
        (
            well.mix(page, 0.27),
            well.mix(panel, 0.45),
            well.mix(page, 0.7),
        )
    } else {
        (
            well.mix(panel, 0.42),
            well.mix(panel, 0.12),
            well.mix(page, 0.46),
        )
    };
    let field_hover = field.mix(fg, 0.07);
    let field_active = field.mix(fg, 0.16);

    let fg_muted = p.fg_inactive.unwrap_or_else(|| fg.mix(panel, 0.4));
    let fg_dim = fg_muted.mix(panel, 0.35);

    let accent = p.accent.unwrap_or(if dark {
        Rgb(203.0, 245.0, 63.0)
    } else {
        Rgb(77.0, 124.0, 15.0)
    });
    // The scheme's own ink for selected text when it reads on the accent,
    // else whichever of black and white reads better.
    let on_accent = p
        .on_selection
        .filter(|ink| ink.contrast(accent) >= 3.0)
        .unwrap_or(if accent.contrast(BLACK) >= accent.contrast(WHITE) {
            BLACK
        } else {
            WHITE
        });
    let accent_hover = accent.mix(if dark { WHITE } else { BLACK }, 0.15);

    let danger = p.negative.unwrap_or(if dark {
        Rgb(255.0, 69.0, 58.0)
    } else {
        Rgb(215.0, 0.0, 21.0)
    });

    Some(DesktopTheme {
        dark,
        page: page.color(),
        page_fg_muted: fg_muted.color(),
        well: well.color(),
        panel: panel.color(),
        raised: raised.color(),
        field: field.color(),
        field_hover: field_hover.color(),
        field_active: field_active.color(),
        // Text-colour alpha, as both built-in palettes do it, so a line
        // holds on every surface of the ladder.
        line: fg.alpha(if dark { 0x1a } else { 0x1f }),
        line_strong: fg.alpha(if dark { 0x33 } else { 0x38 }),
        fg: fg.color(),
        fg_muted: fg_muted.color(),
        fg_dim: fg_dim.color(),
        accent: accent.color(),
        accent_hover: accent_hover.color(),
        accent_soft: accent.alpha(if dark { 0x33 } else { 0x2e }),
        on_accent: on_accent.color(),
        danger: danger.color(),
        danger_soft: danger.alpha(0x24),
        lane: lane.color(),
        lane_alt: lane_alt.color(),
        ruler: ruler.color(),
        grid: fg.alpha(if dark { 0x24 } else { 0x21 }),
    })
}

// ── KDE ──────────────────────────────────────────────────────────────────────

/// Section -> key -> value. kdeglobals is a plain INI file.
fn parse_ini(text: &str) -> BTreeMap<&str, BTreeMap<&str, &str>> {
    let mut out: BTreeMap<&str, BTreeMap<&str, &str>> = BTreeMap::new();
    let mut section = "";
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
        } else if let Some((k, v)) = line.split_once('=') {
            out.entry(section).or_default().insert(k.trim(), v.trim());
        }
    }
    out
}

/// KDE writes colours as "r,g,b" or "r,g,b,a".
fn parse_kde_color(v: &str) -> Option<Rgb> {
    let parts: Vec<f64> = v
        .split(',')
        .map(|p| p.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .ok()?;
    match parts.as_slice() {
        [r, g, b] | [r, g, b, _] => Some(Rgb(*r, *g, *b)),
        _ => None,
    }
}

fn kde_palette(text: &str) -> Palette {
    let ini = parse_ini(text);
    let get = |section: &str, key: &str| {
        ini.get(section)
            .and_then(|s| s.get(key))
            .and_then(|v| parse_kde_color(v))
    };
    Palette {
        window_bg: get("Colors:Window", "BackgroundNormal"),
        view_bg: get("Colors:View", "BackgroundNormal"),
        button_bg: get("Colors:Button", "BackgroundNormal"),
        fg: get("Colors:Window", "ForegroundNormal"),
        fg_inactive: get("Colors:Window", "ForegroundInactive"),
        // Plasma 6 keeps a picked accent in [General]; without one, the
        // scheme's selection colour is its accent.
        accent: get("General", "AccentColor")
            .or_else(|| get("Colors:Selection", "BackgroundNormal")),
        on_selection: get("Colors:Selection", "ForegroundNormal"),
        negative: get("Colors:Window", "ForegroundNegative"),
    }
}

fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
}

fn kdeglobals() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("kdeglobals"))
}

/// A Plasma session. kdeglobals can linger on any desktop a KDE app ever
/// ran on, so it is only trusted under the desktop that keeps it current.
fn is_kde_session() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("KDE")))
        .unwrap_or(false)
}

/// The desktop's scheme, mapped; `None` off Linux, off Plasma, or when the
/// scheme cannot be read.
pub fn read() -> Option<DesktopTheme> {
    if !cfg!(target_os = "linux") || !is_kde_session() {
        return None;
    }
    let text = std::fs::read_to_string(kdeglobals()?).ok()?;
    map_palette(&kde_palette(&text))
}

/// Writes a palette into `System` and turns it on, or (`None`) turns it off.
/// `Theme.dark` follows the desktop while it is on; when it goes off, the
/// caller sets it back to the remembered choice.
pub fn apply(app: &App, theme: Option<&DesktopTheme>) {
    let system = app.global::<System>();
    let Some(t) = theme else {
        system.set_active(false);
        return;
    };
    system.set_page(t.page);
    system.set_page_fg_muted(t.page_fg_muted);
    system.set_well(t.well);
    system.set_panel(t.panel);
    system.set_raised(t.raised);
    system.set_field(t.field);
    system.set_field_hover(t.field_hover);
    system.set_field_active(t.field_active);
    system.set_line(t.line);
    system.set_line_strong(t.line_strong);
    system.set_fg(t.fg);
    system.set_fg_muted(t.fg_muted);
    system.set_fg_dim(t.fg_dim);
    system.set_accent(t.accent);
    system.set_accent_hover(t.accent_hover);
    system.set_accent_soft(t.accent_soft);
    system.set_on_accent(t.on_accent);
    system.set_danger(t.danger);
    system.set_danger_soft(t.danger_soft);
    system.set_lane(t.lane);
    system.set_lane_alt(t.lane_alt);
    system.set_ruler(t.ruler);
    system.set_grid(t.grid);
    app.global::<Theme>().set_dark(t.dark);
    system.set_active(true);
}

/// Follows the scheme while the window is open: once a second, a look at
/// kdeglobals' modification time, and a re-read when it moved. Plasma
/// rewrites the file several times per switch; a poll this slow sees the
/// burst as one change, and a re-read that maps to the same palette changes
/// nothing. Keep the timer alive for as long as it should watch.
pub fn watch(app: &App) -> slint::Timer {
    let timer = slint::Timer::default();
    let Some(path) = kdeglobals().filter(|_| cfg!(target_os = "linux") && is_kde_session()) else {
        return timer;
    };
    let modified =
        |path: &PathBuf| -> Option<SystemTime> { std::fs::metadata(path).ok()?.modified().ok() };
    let mut last = modified(&path);
    let weak = app.as_weak();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_secs(1),
        move || {
            let now = modified(&path);
            if now == last {
                return;
            }
            last = now;
            let Some(app) = weak.upgrade() else { return };
            let theme = read();
            app.global::<System>().set_available(theme.is_some());
            if app.global::<System>().get_active()
                && let Some(theme) = theme
            {
                apply(&app, Some(&theme));
            }
        },
    );
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Breeze Dark (Plasma 6), the parts the mapping reads.
    const BREEZE_DARK: &str = "\
[ColorEffects:Disabled]
Color=56,56,56

[Colors:Button]
BackgroundNormal=41,44,48
ForegroundNormal=252,252,252

[Colors:Selection]
BackgroundNormal=61,174,233
ForegroundNormal=252,252,252

[Colors:View]
BackgroundNormal=20,22,24
ForegroundNormal=252,252,252

[Colors:Window]
BackgroundNormal=32,35,38
ForegroundInactive=161,169,177
ForegroundNegative=218,68,83
ForegroundNormal=252,252,252
";

    /// Breeze Light: the view is *lighter* than the window.
    const BREEZE_LIGHT: &str = "\
[Colors:Button]
BackgroundNormal=252,252,252
[Colors:Selection]
BackgroundNormal=61,174,233
ForegroundNormal=255,255,255
[Colors:View]
BackgroundNormal=255,255,255
[Colors:Window]
BackgroundNormal=239,240,241
ForegroundInactive=112,125,138
ForegroundNegative=218,68,83
ForegroundNormal=35,38,41
[General]
AccentColor=61,174,233,255
";

    fn lum(c: Color) -> f64 {
        Rgb(c.red() as f64, c.green() as f64, c.blue() as f64).lum()
    }

    fn ladder_holds(t: &DesktopTheme) {
        assert!(lum(t.page) < lum(t.well), "page under the well");
        assert!(lum(t.well) < lum(t.panel), "well sunk into the panel");
        assert!(lum(t.panel) < lum(t.raised), "raised above the panel");
        assert_ne!(t.field, t.panel, "a field reads off the panel");
        assert_ne!(t.field_hover, t.field);
        assert_ne!(t.field_active, t.field_hover);
        assert!(lum(t.lane) < lum(t.panel), "lanes are a well in the pane");
        assert_ne!(t.lane, t.lane_alt, "lanes are banded");
        assert!(
            lum(t.ruler) < lum(t.lane).min(lum(t.lane_alt)),
            "ruler under the lanes"
        );
    }

    #[test]
    fn parses_kde_colours() {
        assert_eq!(parse_kde_color("1,2,3"), Some(Rgb(1.0, 2.0, 3.0)));
        assert_eq!(parse_kde_color("1, 2, 3, 255"), Some(Rgb(1.0, 2.0, 3.0)));
        assert_eq!(parse_kde_color("#ffffff"), None);
        assert_eq!(parse_kde_color("1,2"), None);
    }

    #[test]
    fn breeze_dark_maps_to_a_dark_ladder() {
        let t = map_palette(&kde_palette(BREEZE_DARK)).unwrap();
        assert!(t.dark);
        assert_eq!(t.panel, Color::from_rgb_u8(32, 35, 38));
        assert_eq!(t.well, Color::from_rgb_u8(20, 22, 24));
        assert_eq!(t.field, Color::from_rgb_u8(41, 44, 48));
        assert_eq!(t.accent, Color::from_rgb_u8(61, 174, 233));
        assert_eq!(t.danger, Color::from_rgb_u8(218, 68, 83));
        assert_eq!(t.fg_muted, Color::from_rgb_u8(161, 169, 177));
        ladder_holds(&t);
    }

    #[test]
    fn breeze_light_keeps_the_well_sunken() {
        let t = map_palette(&kde_palette(BREEZE_LIGHT)).unwrap();
        assert!(!t.dark);
        assert_eq!(t.panel, Color::from_rgb_u8(239, 240, 241));
        // The white view would be a raised well; it is derived instead.
        assert!(lum(t.well) < lum(t.panel));
        assert_eq!(t.line.alpha(), 0x1f);
        ladder_holds(&t);
    }

    #[test]
    fn same_window_and_button_still_give_a_field() {
        // The scheme on the machine this was written on: button == window.
        let text = "\
[Colors:Button]
BackgroundNormal=24,32,48
[Colors:View]
BackgroundNormal=21,29,43
[Colors:Window]
BackgroundNormal=24,32,48
ForegroundNormal=211,218,227
[General]
AccentColor=104,107,111
";
        let t = map_palette(&kde_palette(text)).unwrap();
        assert!(t.dark);
        ladder_holds(&t);
    }

    #[test]
    fn on_accent_reads_on_the_accent() {
        // A pale accent with the scheme's white selection ink: white fails,
        // so the ink falls back to black.
        let text = "\
[Colors:Selection]
BackgroundNormal=230,230,120
ForegroundNormal=255,255,255
[Colors:Window]
BackgroundNormal=32,35,38
ForegroundNormal=252,252,252
";
        let t = map_palette(&kde_palette(text)).unwrap();
        assert_eq!(t.on_accent, Color::from_rgb_u8(0, 0, 0));
    }

    #[test]
    fn no_window_colours_is_no_theme() {
        assert!(map_palette(&kde_palette("[General]\nAccentColor=1,2,3\n")).is_none());
    }
}
