// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 John Long

//! Persists the sound, the active preset, volume and window size between runs in an
//! INI-style file under the XDG config dir (usually
//! ~/.config/noise-generator/settings.ini). GLib's KeyFile is used instead of
//! GSettings, which would need an installed schema.

use std::path::{Path, PathBuf};

use gtk::glib::{self, KeyFile, KeyFileFlags};

use crate::noise::{self, BAND_COUNT, MAX_DB, MIN_DB, Preset, PresetRef, Setting, Sound};

const EQ_GROUP: &str = "eq";
const SOUND_KEY: &str = "sound";
const TONE_KEY: &str = "tone";
// Separate keys, so a saved preset named like a built-in one stays distinct.
const BUILTIN_PRESET_KEY: &str = "builtin_preset";
const USER_PRESET_KEY: &str = "user_preset";
const OUTPUT_GROUP: &str = "output";
const VOLUME_KEY: &str = "volume";
const DEFAULT_VOLUME: f32 = 0.5;
const WINDOW_GROUP: &str = "window";
const WIDTH_KEY: &str = "width";
const HEIGHT_KEY: &str = "height";
const MAXIMIZED_KEY: &str = "maximized";
const EQ_EXPANDED_KEY: &str = "eq_expanded";

pub struct Settings {
    pub setting: Setting,
    /// The preset `setting` came from, if it wasn't changed since.
    pub preset: Option<PresetRef>,
    pub volume: f32,
    pub window: WindowState,
}

/// The window's unmaximized size, whether it was maximized, and whether the
/// custom equalizer was open. A `None` size means the window opens at its
/// natural size.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowState {
    pub size: Option<(i32, i32)>,
    pub maximized: bool,
    pub eq_expanded: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            setting: Setting::default(),
            // The default sound is white noise, so its button starts pressed.
            preset: Some(PresetRef::Builtin(Preset::White)),
            volume: DEFAULT_VOLUME,
            window: WindowState::default(),
        }
    }
}

impl Settings {
    /// Loads saved settings. Missing or malformed values fall back to their
    /// defaults individually, so a hand-edited file never prevents startup.
    pub fn load() -> Self {
        Self::load_from(&path())
    }

    pub fn save(&self) -> Result<(), glib::Error> {
        self.save_to(&path())
    }

    fn load_from(path: &Path) -> Self {
        let file = KeyFile::new();
        if file.load_from_file(path, KeyFileFlags::NONE).is_err() {
            return Self::default();
        }
        let setting = read_setting(&file, EQ_GROUP);
        let preset = read_preset(&file);
        let volume = file
            .double(OUTPUT_GROUP, VOLUME_KEY)
            .map_or(DEFAULT_VOLUME, |v| (v as f32).clamp(0.0, 1.0));
        Self {
            setting,
            preset,
            volume,
            window: read_window(&file),
        }
    }

    fn save_to(&self, path: &Path) -> Result<(), glib::Error> {
        let file = KeyFile::new();
        write_setting(&file, EQ_GROUP, &self.setting);
        match &self.preset {
            Some(PresetRef::Builtin(preset)) => {
                file.set_string(EQ_GROUP, BUILTIN_PRESET_KEY, preset.label())
            }
            Some(PresetRef::User(name)) => file.set_string(EQ_GROUP, USER_PRESET_KEY, name),
            None => {}
        }
        file.set_double(OUTPUT_GROUP, VOLUME_KEY, self.volume as f64);
        if let Some((width, height)) = self.window.size {
            file.set_integer(WINDOW_GROUP, WIDTH_KEY, width);
            file.set_integer(WINDOW_GROUP, HEIGHT_KEY, height);
        }
        file.set_boolean(WINDOW_GROUP, MAXIMIZED_KEY, self.window.maximized);
        file.set_boolean(WINDOW_GROUP, EQ_EXPANDED_KEY, self.window.eq_expanded);
        save_key_file(&file, path)
    }
}

/// Reads the active preset. An unknown built-in label counts as no preset;
/// whether a user preset still exists is up to the caller.
fn read_preset(file: &KeyFile) -> Option<PresetRef> {
    if let Ok(label) = file.string(EQ_GROUP, BUILTIN_PRESET_KEY) {
        return Preset::from_label(&label).map(PresetRef::Builtin);
    }
    let name = file.string(EQ_GROUP, USER_PRESET_KEY).ok()?;
    Some(PresetRef::User(name.to_string()))
}

/// Reads the window state. The size is used only if both dimensions are
/// present and positive; GTK itself enforces the minimum size.
fn read_window(file: &KeyFile) -> WindowState {
    let dimension = |key| file.integer(WINDOW_GROUP, key).ok().filter(|v| *v > 0);
    WindowState {
        size: dimension(WIDTH_KEY).zip(dimension(HEIGHT_KEY)),
        maximized: file.boolean(WINDOW_GROUP, MAXIMIZED_KEY).unwrap_or(false),
        eq_expanded: file.boolean(WINDOW_GROUP, EQ_EXPANDED_KEY).unwrap_or(false),
    }
}

pub fn config_dir() -> PathBuf {
    glib::user_config_dir().join("noise-generator")
}

fn path() -> PathBuf {
    config_dir().join("settings.ini")
}

/// Keys like `band_31`, `band_1k` keep the file readable and hand-editable.
fn band_key(band: usize) -> String {
    format!("band_{}", noise::band_label(band))
}

/// Reads a sound and its equalizer settings from `group`:
///
/// ```ini
/// sound=tone      # or grey, green, custom
/// tone=-4         # dB/octave, for sound=tone
/// band_31=6       # ...and so on, for sound=custom
/// ```
///
/// A missing or unknown `sound` means the custom EQ, so plain band levels
/// (as older versions wrote them) still load.
pub fn read_setting(file: &KeyFile, group: &str) -> Setting {
    let sound = match file.string(group, SOUND_KEY).ok().as_deref() {
        Some("tone") => Sound::Tone(file.double(group, TONE_KEY).map_or(0.0, |v| v as f32)),
        Some("grey") => Sound::Grey,
        Some("green") => Sound::Green,
        _ => Sound::Custom,
    };
    Setting::new(sound, read_bands(file, group))
}

/// Writes a sound to `group`. Band levels are written only for the custom
/// EQ: the colors' are implied.
pub fn write_setting(file: &KeyFile, group: &str, setting: &Setting) {
    let name = match setting.sound {
        Sound::Tone(slope) => {
            file.set_double(group, TONE_KEY, slope as f64);
            "tone"
        }
        Sound::Grey => "grey",
        Sound::Green => "green",
        Sound::Custom => {
            write_bands(file, group, &setting.band_db);
            "custom"
        }
    };
    file.set_string(group, SOUND_KEY, name);
}

/// Reads EQ levels from `group`. Each missing or malformed band falls back
/// to 0 dB on its own, and out-of-range values are clamped.
fn read_bands(file: &KeyFile, group: &str) -> [f32; BAND_COUNT] {
    std::array::from_fn(|band| {
        file.double(group, &band_key(band))
            .map_or(0.0, |db| (db as f32).clamp(MIN_DB, MAX_DB))
    })
}

fn write_bands(file: &KeyFile, group: &str, band_db: &[f32; BAND_COUNT]) {
    for (band, db) in band_db.iter().enumerate() {
        file.set_double(group, &band_key(band), *db as f64);
    }
}

/// Writes `file` to `path`, creating parent directories as needed.
pub fn save_key_file(file: &KeyFile, path: &Path) -> Result<(), glib::Error> {
    if let Some(dir) = path.parent() {
        // Surface a directory error through the save error below.
        let _ = std::fs::create_dir_all(dir);
    }
    file.save_to_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    #[test]
    fn round_trips_through_file() {
        let dir = TempDir::new("round_trip");
        let path = dir.join("nested/settings.ini");
        let saved = Settings {
            setting: Preset::Pink.setting(),
            preset: Some(PresetRef::Builtin(Preset::Pink)),
            volume: 0.3,
            window: WindowState {
                size: Some((640, 480)),
                maximized: true,
                eq_expanded: true,
            },
        };
        saved.save_to(&path).unwrap();

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.setting, saved.setting);
        assert_eq!(loaded.preset, saved.preset);
        assert_eq!(loaded.volume, saved.volume);
        assert_eq!(loaded.window, saved.window);
    }

    #[test]
    fn round_trips_user_preset() {
        let dir = TempDir::new("user_preset");
        let path = dir.join("settings.ini");
        // A user preset may share a built-in's label; it must stay a user preset.
        let saved = Settings {
            preset: Some(PresetRef::User("Pink".into())),
            ..Default::default()
        };
        saved.save_to(&path).unwrap();

        assert_eq!(Settings::load_from(&path).preset, saved.preset);
    }

    #[test]
    fn unknown_builtin_preset_is_ignored() {
        let dir = TempDir::new("unknown_builtin");
        let path = dir.join("settings.ini");
        std::fs::write(&path, "[eq]\nbuiltin_preset=Plaid\n").unwrap();

        assert_eq!(Settings::load_from(&path).preset, None);
    }

    #[test]
    fn bad_values_fall_back_individually() {
        let dir = TempDir::new("bad_values");
        let path = dir.join("settings.ini");
        std::fs::write(&path, "[eq]\nband_1k=99\nband_31=oops\nband_125=-6\n").unwrap();

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.setting.sound, Sound::Custom); // bands without a sound
        let bands = loaded.setting.band_db;
        assert_eq!(bands[6], MAX_DB); // clamped
        assert_eq!(bands[1], 0.0); // unparsable -> default
        assert_eq!(bands[3], -6.0);
        assert_eq!(bands[0], 0.0); // missing -> default
        assert_eq!(loaded.volume, DEFAULT_VOLUME); // missing -> default
        assert_eq!(loaded.window, WindowState::default());
    }

    #[test]
    fn missing_file_gives_defaults() {
        let loaded = Settings::load_from(&TempDir::new("missing").join("settings.ini"));
        assert_eq!(loaded.setting, Preset::White.setting());
        assert_eq!(loaded.preset, Some(PresetRef::Builtin(Preset::White)));
        assert_eq!(loaded.volume, DEFAULT_VOLUME);
    }

    #[test]
    fn sounds_round_trip_through_file() {
        let dir = TempDir::new("sounds");
        let path = dir.join("settings.ini");
        let custom: [f32; BAND_COUNT] = std::array::from_fn(|i| i as f32 - 3.0);
        for setting in [
            Setting::new(Sound::Tone(-4.0), [0.0; BAND_COUNT]),
            Setting::new(Sound::Grey, [0.0; BAND_COUNT]),
            Setting::new(Sound::Green, [0.0; BAND_COUNT]),
            Setting::new(Sound::Custom, custom),
        ] {
            let saved = Settings {
                setting,
                ..Default::default()
            };
            saved.save_to(&path).unwrap();
            assert_eq!(Settings::load_from(&path).setting, setting);
        }
        // A hand-edited tone off the slider's steps snaps back onto them.
        std::fs::write(&path, "[eq]\nsound=tone\ntone=-4.4\n").unwrap();
        assert_eq!(Settings::load_from(&path).setting.sound, Sound::Tone(-4.0));
    }

    fn key_file(contents: &str) -> KeyFile {
        let file = KeyFile::new();
        file.load_from_data(contents, KeyFileFlags::NONE).unwrap();
        file
    }

    #[test]
    fn partial_or_invalid_size_is_ignored() {
        let only_width = read_window(&key_file("[window]\nwidth=800\n"));
        assert_eq!(only_width.size, None);
        let negative = read_window(&key_file(
            "[window]\nwidth=-5\nheight=600\nmaximized=true\n",
        ));
        assert_eq!(
            negative,
            WindowState {
                size: None,
                maximized: true,
                eq_expanded: false,
            }
        );
    }
}
