// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer and Concat contributors

//! What the window remembers between runs, as one small JSON file in the
//! app's config directory. None of it is project state: the theme, which
//! models are chosen, which languages. A missing or unreadable file is the
//! defaults, never an error.

use puppetcat_host::AppDirs;
use serde::{Deserialize, Serialize};

const FILE: &str = "settings.json";

/// Remembered preferences.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Preferences {
    /// The dark theme. `None` is the app's default, which is light.
    pub dark: Option<bool>,
    /// Settings > Appearance > System (Linux): the desktop's colour scheme
    /// rather than `dark`'s. `None` follows it on a fresh install, where
    /// no theme was ever chosen; see desktop_theme.rs.
    pub system_theme: Option<bool>,
    /// The chosen transcriber model id, e.g. "base.en".
    pub transcriber_model: Option<String>,
    /// The chosen speech model id.
    pub tts_model: Option<String>,
    /// The chosen Kokoro speaker id.
    pub tts_voice: Option<i32>,
    /// Row in the transcriber's language list.
    pub transcribe_language: Option<i32>,
    /// Row in the interface language list.
    pub language: Option<usize>,
    /// Where an export renders before the finished file moves to wherever
    /// the user asked for it. `None` renders straight in place, the old
    /// behaviour. Set this to somewhere fast and local when the real
    /// destination is slow or unreliable for a render's worth of sustained
    /// writing - an external or network drive, say - and only the already-
    /// finished file need cross it.
    pub temp_export_folder: Option<String>,
    /// Fast preview: heavy footage previews from a small proxy copy, made
    /// once in the project's cache (see Studio's proxies). `None` is the
    /// platform's default - on for Linux, where a handheld's CPU cannot
    /// decode 4K HEVC in real time, off elsewhere.
    pub fast_preview: Option<bool>,
}

impl Preferences {
    /// Reads the file, or the defaults when there is none.
    pub fn load(dirs: &AppDirs) -> Self {
        std::fs::read(dirs.config.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes the file. Best effort: a preference that did not stick is
    /// not worth interrupting anyone over.
    pub fn save(&self, dirs: &AppDirs) {
        let _ = std::fs::create_dir_all(&dirs.config);
        if let Ok(encoded) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(dirs.config.join(FILE), encoded);
        }
    }
}
