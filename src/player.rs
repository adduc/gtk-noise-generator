// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 John Long

//! UI-side playback state: play/pause, volume, tone, and which preset is active.
//! The window, the presets popover and MPRIS all go through `Player`, so
//! they always agree, and listeners hear about every change.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;
use gtk::{Button, Label, Scale};

use crate::audio::Controls;
use crate::noise::{self, BAND_COUNT, Preset, PresetRef, Setting, Sound};
use crate::user_presets::PresetLibrary;

/// The preset the sound currently matches, or none once changed.
/// Kept free of widgets so its rules can be unit-tested; `Player` applies
/// the results and notifies listeners. Setters return whether it changed.
#[derive(Debug, Default)]
struct CurrentPreset(Option<PresetRef>);

impl CurrentPreset {
    fn get(&self) -> Option<&PresetRef> {
        self.0.as_ref()
    }

    fn set(&mut self, preset: Option<PresetRef>) -> bool {
        if self.0 == preset {
            return false;
        }
        self.0 = preset;
        true
    }

    /// Accepts a preset remembered from the last run only if it still exists
    /// (`saved` is its setting, if so) and the sound still matches it: it may
    /// have been edited or deleted while the app was closed.
    fn restore(&mut self, preset: PresetRef, saved: Option<Setting>, playing: Setting) -> bool {
        saved == Some(playing) && self.set(Some(preset))
    }

    fn is_user_preset(&self, name: &str) -> bool {
        matches!(&self.0, Some(PresetRef::User(n)) if n == name)
    }

    fn renamed(&mut self, old: &str, new: &str) -> bool {
        self.is_user_preset(old) && self.set(Some(PresetRef::User(new.to_string())))
    }

    fn deleted(&mut self, name: &str) -> bool {
        self.is_user_preset(name) && self.set(None)
    }

    /// Display name, e.g. "Pink noise" or a preset name.
    fn title(&self) -> String {
        match &self.0 {
            Some(PresetRef::Builtin(preset)) => format!("{} noise", preset.label()),
            Some(PresetRef::User(name)) => name.clone(),
            None => "Custom noise".to_string(),
        }
    }

    /// The preset `delta` places away in `cycle`, wrapping around.
    /// `cycle` must not be empty.
    fn step<'a>(&self, cycle: &'a [PresetRef], delta: isize) -> &'a PresetRef {
        let len = cycle.len() as isize;
        let position = cycle.iter().position(|p| Some(p) == self.get());
        let index = match position {
            Some(i) => (i as isize + delta).rem_euclid(len),
            // From a custom EQ, "next" starts at the top and "previous" at the end.
            None if delta > 0 => 0,
            None => len - 1,
        };
        &cycle[index as usize]
    }
}

/// The widgets `Player` drives. It takes over their signals.
pub struct Widgets {
    /// One per EQ band. Moving one switches to the custom EQ.
    pub sliders: Vec<Scale>,
    /// Picks a dedicated slope generator, in dB/octave.
    pub tone: Scale,
    /// Describes the sound: its slope, its curve, or the custom EQ.
    pub tone_caption: Label,
    pub volume: Scale,
    pub play_button: Button,
}

pub struct Player {
    controls: Arc<Controls>,
    library: Rc<PresetLibrary>,
    sliders: Vec<Scale>,
    tone: Scale,
    tone_caption: Label,
    volume: Scale,
    play_button: Button,
    playing: Cell<bool>,
    current: RefCell<CurrentPreset>,
    /// What's playing: a dedicated generator, or the custom EQ.
    sound: Cell<Sound>,
    /// True while the sliders are being moved to show a sound, so that
    /// doesn't count as a tweak.
    applying: Cell<bool>,
    /// True while the tone slider is being moved to match the sound, so that
    /// doesn't in turn pick a new one.
    syncing_tone: Cell<bool>,
    listeners: RefCell<Vec<Box<dyn Fn()>>>,
}

impl Player {
    /// Takes over the given widgets' signals: tone picks a slope generator,
    /// the sliders switch to the custom EQ, volume feeds the audio, and the
    /// button toggles playback. The sliders must already show `sound`'s levels.
    pub fn new(
        controls: Arc<Controls>,
        library: Rc<PresetLibrary>,
        widgets: Widgets,
        sound: Sound,
    ) -> Rc<Self> {
        let Widgets {
            sliders,
            tone,
            tone_caption,
            volume,
            play_button,
        } = widgets;
        let player = Rc::new(Self {
            controls,
            library,
            sliders,
            tone,
            tone_caption,
            volume,
            play_button,
            playing: Cell::new(false),
            current: RefCell::default(),
            sound: Cell::new(sound),
            applying: Cell::new(false),
            syncing_tone: Cell::new(false),
            listeners: RefCell::new(Vec::new()),
        });

        // Handlers hold strong refs: the player lives as long as the window.
        for (band, slider) in player.sliders.iter().enumerate() {
            let p = player.clone();
            slider.connect_value_changed(move |s| {
                p.controls.set_band_db(band, s.value() as f32);
                if !p.applying.get() {
                    // Shaping the EQ by hand takes over from any generator.
                    p.set_sound(Sound::Custom);
                    p.update_current(|c| c.set(None));
                    p.sync_tone();
                }
            });
        }
        let p = player.clone();
        player.tone.connect_value_changed(move |s| {
            if !p.syncing_tone.get() {
                p.set_slope(s.value() as f32);
            }
        });
        player.sync_tone();
        let p = player.clone();
        player.volume.connect_value_changed(move |s| {
            p.controls.set_volume(s.value() as f32);
            p.notify();
        });
        let p = player.clone();
        player.play_button.connect_clicked(move |_| p.toggle());
        player
    }

    pub fn library(&self) -> &PresetLibrary {
        &self.library
    }

    /// Registers a callback run after any change to playback, volume or preset.
    pub fn connect_changed(&self, f: impl Fn() + 'static) {
        self.listeners.borrow_mut().push(Box::new(f));
    }

    fn notify(&self) {
        for listener in self.listeners.borrow().iter() {
            listener();
        }
    }

    /// Changes the current preset, notifying listeners if it changed. The
    /// borrow ends before notifying, since listeners read the current preset.
    fn update_current(&self, change: impl FnOnce(&mut CurrentPreset) -> bool) {
        let changed = change(&mut self.current.borrow_mut());
        if changed {
            // The tone caption names curved presets, so it follows too.
            self.sync_tone();
            self.notify();
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playing.get()
    }

    pub fn set_playing(&self, playing: bool) {
        if self.playing.replace(playing) == playing {
            return;
        }
        self.controls.set_playing(playing);
        self.play_button
            .set_label(if playing { "Pause" } else { "Play" });
        self.notify();
    }

    pub fn toggle(&self) {
        self.set_playing(!self.is_playing());
    }

    pub fn volume(&self) -> f32 {
        self.volume.value() as f32
    }

    /// Moves the volume slider, whose handler updates audio and listeners.
    pub fn set_volume(&self, volume: f32) {
        self.volume.set_value(volume.clamp(0.0, 1.0) as f64);
    }

    pub fn band_db(&self) -> [f32; BAND_COUNT] {
        std::array::from_fn(|band| self.sliders[band].value() as f32)
    }

    /// What's playing, with the equalizer settings.
    pub fn setting(&self) -> Setting {
        Setting::new(self.sound.get(), self.band_db())
    }

    /// Display name for the current sound, e.g. "Pink noise", a preset name,
    /// or "−4 dB/octave noise" for a tone between the named colors.
    pub fn title(&self) -> String {
        let current = self.current.borrow();
        match (current.get(), self.sound.get()) {
            (None, Sound::Tone(slope)) => format!("{} noise", noise::format_slope(slope)),
            _ => current.title(),
        }
    }

    fn set_sound(&self, sound: Sound) {
        self.sound.set(sound);
        self.controls.set_sound(sound);
    }

    /// Plays the slope generator for `slope` dB/octave. If that's one of the
    /// colors, it becomes the current preset.
    fn set_slope(&self, slope: f32) {
        match Preset::from_slope(slope) {
            Some(preset) => {
                self.apply(PresetRef::Builtin(preset));
            }
            None => {
                self.apply_setting(Setting::new(Sound::Tone(slope), self.band_db()));
                self.mark_current(None);
                // The title depends on the slope even when the preset didn't change.
                self.notify();
            }
        }
    }

    /// Plays `setting`, showing its levels on the sliders.
    fn apply_setting(&self, setting: Setting) {
        // Levels first, so switching to the custom EQ starts from the right ones.
        self.applying.set(true);
        for (slider, db) in self.sliders.iter().zip(setting.band_db) {
            slider.set_value(db as f64);
        }
        self.applying.set(false);
        self.set_sound(setting.sound);
        self.sync_tone();
    }

    /// Points the tone slider at the sound's slope (or, for a curve or the
    /// custom EQ, the nearest one) and describes the sound.
    fn sync_tone(&self) {
        let sound = self.sound.get();
        let slope = match sound {
            Sound::Tone(slope) => slope,
            _ => noise::nearest_slope(&self.band_db()),
        };
        self.syncing_tone.set(true);
        self.tone.set_value(slope as f64);
        self.syncing_tone.set(false);
        let caption = match sound {
            Sound::Tone(slope) => noise::format_slope(slope),
            Sound::Grey => "Grey curve".to_string(),
            Sound::Green => "Green curve".to_string(),
            Sound::Custom => "Custom EQ".to_string(),
        };
        self.tone_caption.set_label(&caption);
        // Dimmed while it doesn't describe the sound, but still usable.
        let is_tone = matches!(sound, Sound::Tone(_));
        self.tone.set_opacity(if is_tone { 1.0 } else { 0.55 });
    }

    pub fn current(&self) -> Option<PresetRef> {
        self.current.borrow().get().cloned()
    }

    /// A preset's setting, or None if it's a user preset that no longer exists.
    fn preset_setting(&self, preset: &PresetRef) -> Option<Setting> {
        match preset {
            PresetRef::Builtin(p) => Some(p.setting()),
            PresetRef::User(name) => self.library.get(name),
        }
    }

    /// Plays a preset. Returns false if a user preset is gone.
    pub fn apply(&self, preset: PresetRef) -> bool {
        let Some(setting) = self.preset_setting(&preset) else {
            return false;
        };
        self.apply_setting(setting);
        self.mark_current(Some(preset));
        true
    }

    /// Records which preset the sound matches without changing it (e.g.
    /// right after saving it under a name).
    pub fn mark_current(&self, preset: Option<PresetRef>) {
        self.update_current(|c| c.set(preset));
    }

    /// Marks a preset remembered from the last run as current, if it still
    /// exists and matches what's playing.
    pub fn restore_current(&self, preset: PresetRef) {
        let saved = self.preset_setting(&preset);
        let playing = self.setting();
        self.update_current(|c| c.restore(preset, saved, playing));
    }

    pub fn preset_renamed(&self, old: &str, new: &str) {
        self.update_current(|c| c.renamed(old, new));
    }

    pub fn preset_deleted(&self, name: &str) {
        self.update_current(|c| c.deleted(name));
    }

    /// Steps `delta` places through built-in presets, then saved ones,
    /// wrapping around.
    pub fn step_preset(&self, delta: isize) {
        let cycle: Vec<PresetRef> = Preset::ALL
            .into_iter()
            .map(PresetRef::Builtin)
            .chain(self.library.names().into_iter().map(PresetRef::User))
            .collect();
        let next = self.current.borrow().step(&cycle, delta).clone();
        self.apply(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(name: &str) -> PresetRef {
        PresetRef::User(name.to_string())
    }

    fn current(preset: Option<PresetRef>) -> CurrentPreset {
        CurrentPreset(preset)
    }

    #[test]
    fn set_reports_only_real_changes() {
        let mut c = current(None);
        assert!(!c.set(None));
        assert!(c.set(Some(user("Rain"))));
        assert!(!c.set(Some(user("Rain"))));
        assert!(c.set(None)); // a slider tweak
        assert_eq!(c.get(), None);
    }

    #[test]
    fn titles() {
        assert_eq!(current(None).title(), "Custom noise");
        assert_eq!(
            current(Some(PresetRef::Builtin(Preset::Pink))).title(),
            "Pink noise"
        );
        assert_eq!(current(Some(user("Rain"))).title(), "Rain");
    }

    #[test]
    fn renaming_the_current_preset_follows_it() {
        let mut c = current(Some(user("rain")));
        assert!(c.renamed("rain", "Rain"));
        assert_eq!(c.get(), Some(&user("Rain")));
    }

    #[test]
    fn renaming_another_preset_changes_nothing() {
        let mut c = current(Some(user("Rain")));
        assert!(!c.renamed("Wind", "Gale"));
        assert_eq!(c.get(), Some(&user("Rain")));

        // A built-in sharing the old name is not a user preset.
        let mut c = current(Some(PresetRef::Builtin(Preset::Pink)));
        assert!(!c.renamed("Pink", "Rose"));
        assert_eq!(c.get(), Some(&PresetRef::Builtin(Preset::Pink)));
    }

    #[test]
    fn deleting_the_current_preset_clears_it() {
        let mut c = current(Some(user("Rain")));
        assert!(c.deleted("Rain"));
        assert_eq!(c.get(), None);
        assert_eq!(c.title(), "Custom noise");
    }

    #[test]
    fn deleting_another_preset_changes_nothing() {
        let mut c = current(Some(user("Rain")));
        assert!(!c.deleted("Wind"));
        assert_eq!(c.get(), Some(&user("Rain")));

        let mut c = current(None);
        assert!(!c.deleted("Rain"));
    }

    #[test]
    fn restore_requires_an_unchanged_preset() {
        let pink = Preset::Pink.setting();
        let rain = user("Rain");

        let mut c = current(None);
        assert!(!c.restore(rain.clone(), None, pink)); // deleted since
        let edited = Setting::new(Sound::Custom, pink.band_db); // same levels, not a tone
        assert!(!c.restore(rain.clone(), Some(edited), pink)); // edited since
        assert_eq!(c.get(), None);

        assert!(c.restore(rain.clone(), Some(pink), pink));
        assert_eq!(c.get(), Some(&rain));
    }

    fn cycle() -> Vec<PresetRef> {
        Preset::ALL
            .into_iter()
            .map(PresetRef::Builtin)
            .chain([user("Rain"), user("Wind")])
            .collect()
    }

    #[test]
    fn step_moves_and_wraps_both_ways() {
        let cycle = cycle();
        let first = &cycle[0];
        let last = cycle.last().unwrap();

        assert_eq!(current(Some(first.clone())).step(&cycle, 1), &cycle[1]);
        assert_eq!(current(Some(cycle[1].clone())).step(&cycle, -1), first);
        assert_eq!(current(Some(last.clone())).step(&cycle, 1), first);
        assert_eq!(current(Some(first.clone())).step(&cycle, -1), last);
    }

    #[test]
    fn step_from_custom_eq_starts_at_an_end() {
        let cycle = cycle();
        assert_eq!(current(None).step(&cycle, 1), &cycle[0]);
        assert_eq!(current(None).step(&cycle, -1), cycle.last().unwrap());
    }

    #[test]
    fn step_from_a_preset_missing_from_the_cycle_starts_at_an_end() {
        // Treated like a custom EQ rather than panicking.
        let cycle = cycle();
        assert_eq!(current(Some(user("Gone"))).step(&cycle, 1), &cycle[0]);
    }
}
