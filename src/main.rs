// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 John Long

mod audio;
mod color;
mod dsp;
mod mpris;
mod noise;
mod player;
mod settings;
#[cfg(test)]
mod test_util;
mod user_presets;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;
use gtk::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, Entry, Expander, Grid, Label,
    ListBox, MenuButton, Orientation, Popover, PositionType, Scale, ScrolledWindow, ToggleButton,
    glib,
};

use audio::Controls;
use noise::{BAND_COUNT, MAX_DB, MAX_SLOPE, MIN_DB, MIN_SLOPE, Preset, PresetRef, SLOPE_STEP};
use player::{Player, Widgets};
use settings::{Settings, WindowState};
use user_presets::PresetLibrary;

const APP_ID: &str = "us.jlong.NoiseGenerator";

fn main() -> glib::ExitCode {
    // Apply saved settings before audio starts, so the first sound is already right.
    let settings = Settings::load();
    let controls = Controls::new(&settings.setting, settings.volume);

    // The stream must stay alive for the whole program, so it lives here in
    // main (cpal streams are not Send, so it can't move into GTK callbacks freely).
    let _stream = match audio::start(controls.clone()) {
        Ok(stream) => Some(stream),
        Err(err) => {
            eprintln!("failed to start audio: {err}");
            None
        }
    };

    let app = Application::builder().application_id(APP_ID).build();
    // The icon is installed under the app ID (see data/icons). GNOME on Wayland
    // takes it from the .desktop file; this covers X11 and other desktops.
    // It must run in startup: GTK isn't initialized until the app starts.
    app.connect_startup(|_| {
        gtk::Window::set_default_icon_name(APP_ID);
        load_css();
    });
    app.connect_activate(move |app| {
        // Launching again activates the running instance: show its window
        // rather than building a second one.
        match app.active_window() {
            Some(window) => window.present(),
            None => build_ui(app, controls.clone(), &settings),
        }
    });
    app.run()
}

/// The pressed color button takes the accent color, like the Play button,
/// so the playing color stands out from the rest. GTK's built-in theme
/// names its accent `theme_selected_bg_color` and paints buttons with a
/// background *image*, so the color goes there; hover and press shade it
/// the way the theme shades its own accent buttons.
const CSS: &str = "
.color-buttons > button:checked {
    color: @theme_selected_fg_color;
    background-image: image(@theme_selected_bg_color);
    border-color: shade(@theme_selected_bg_color, 0.8);
}
.color-buttons > button:checked:hover {
    background-image: image(shade(@theme_selected_bg_color, 1.08));
}
.color-buttons > button:checked:active {
    background-image: image(shade(@theme_selected_bg_color, 0.9));
}
";

fn load_css() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn build_ui(app: &Application, controls: Arc<Controls>, settings: &Settings) {
    // Controls first: the Player wires them up, and the layout below needs it.
    let sliders: Vec<Scale> = (0..BAND_COUNT)
        .map(|band| {
            let scale = Scale::with_range(Orientation::Vertical, MIN_DB as f64, MAX_DB as f64, 1.0);
            // Vertical scales put the minimum at the top by default.
            scale.set_inverted(true);
            scale.set_value(settings.setting.band_db[band] as f64);
            scale.set_digits(0);
            scale.set_draw_value(true);
            scale.set_value_pos(PositionType::Top);
            // A minimum height; the sliders grow when the window is enlarged.
            scale.set_height_request(220);
            scale.set_vexpand(true);
            scale.add_mark(0.0, PositionType::Right, None);
            scale
        })
        .collect();
    // Tone: one slider for the straight-line colors, deep on the left.
    let tone = Scale::with_range(
        Orientation::Horizontal,
        MIN_SLOPE as f64,
        MAX_SLOPE as f64,
        SLOPE_STEP as f64,
    );
    tone.set_hexpand(true);
    tone.set_draw_value(false);
    // It's a position between two ends, not an amount: no fill from the left.
    tone.set_has_origin(false);
    // Snap to whole steps, so the EQ stays on whole dB and presets are exact.
    tone.set_round_digits(0);
    for preset in Preset::ALL {
        if let Some(slope) = preset.slope() {
            tone.add_mark(slope as f64, PositionType::Bottom, Some(preset.label()));
        }
    }
    let tone_caption = Label::builder()
        .xalign(1.0)
        .width_chars(14)
        .css_classes(["dim-label", "numeric"])
        .build();

    let volume = Scale::with_range(Orientation::Horizontal, 0.0, 1.0, 0.01);
    volume.set_value(settings.volume as f64);
    volume.set_hexpand(true);
    volume.set_draw_value(false);
    let play = Button::builder()
        .label("Play")
        .halign(Align::Center)
        .width_request(140)
        .css_classes(["suggested-action", "pill"])
        .build();
    let player = Player::new(
        controls,
        Rc::new(PresetLibrary::open()),
        Widgets {
            sliders: sliders.clone(),
            tone: tone.clone(),
            tone_caption: tone_caption.clone(),
            volume: volume.clone(),
            play_button: play.clone(),
        },
        settings.setting.sound,
    );
    if let Some(preset) = settings.preset.clone() {
        player.restore_current(preset);
    }

    let root = GtkBox::builder()
        .orientation(Orientation::Vertical)
        .spacing(18)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build();

    let title = Label::builder()
        .label("Noise Generator")
        .css_classes(["title-1"])
        .build();
    root.append(&title);

    // Presets: built-in noise colors, plus the user's own saved presets.
    let preset_row = GtkBox::builder()
        .orientation(Orientation::Horizontal)
        .halign(Align::Center)
        .spacing(12)
        .build();
    let builtin_presets = GtkBox::builder()
        .orientation(Orientation::Horizontal)
        .css_classes(["linked", "color-buttons"])
        .build();
    // Toggle buttons in one group, like radio buttons: the playing color
    // stays pressed. None is pressed for an in-between tone, a custom EQ or
    // a saved preset.
    let color_buttons: Vec<(Preset, ToggleButton)> = Preset::ALL
        .into_iter()
        .map(|preset| {
            let button = ToggleButton::builder()
                .label(preset.label())
                .tooltip_text(preset.description())
                .build();
            (preset, button)
        })
        .collect();
    // True while the buttons are being set to match the player, so that
    // doesn't count as a click.
    let syncing_buttons = Rc::new(Cell::new(false));
    for (preset, button) in &color_buttons {
        if let Some((_, first)) = color_buttons.first()
            && first != button
        {
            button.set_group(Some(first));
        }
        let (player, syncing, preset) = (player.clone(), syncing_buttons.clone(), *preset);
        button.connect_toggled(move |button| {
            // Toggled fires for the button released, too; act on the pressed one.
            if button.is_active() && !syncing.get() {
                player.apply(PresetRef::Builtin(preset));
            }
        });
        builtin_presets.append(button);
    }
    let sync_buttons = {
        let player = player.clone();
        move || {
            let current = player.current();
            syncing_buttons.set(true);
            for (preset, button) in &color_buttons {
                button.set_active(current == Some(PresetRef::Builtin(*preset)));
            }
            syncing_buttons.set(false);
        }
    };
    sync_buttons();
    player.connect_changed(sync_buttons);
    preset_row.append(&builtin_presets);
    preset_row.append(&PresetMenu::build(player.clone()));
    root.append(&preset_row);

    // Tone and volume share a grid so their labels and sliders line up.
    let controls_grid = Grid::builder().row_spacing(12).column_spacing(12).build();
    let row_label = |text: &str| Label::builder().label(text).xalign(0.0).build();
    controls_grid.attach(&row_label("Tone"), 0, 0, 1, 1);
    controls_grid.attach(&tone, 1, 0, 1, 1);
    controls_grid.attach(&tone_caption, 2, 0, 1, 1);
    controls_grid.attach(&row_label("Volume"), 0, 1, 1, 1);
    controls_grid.attach(&volume, 1, 1, 1, 1);
    root.append(&controls_grid);
    root.append(&play);

    // Custom equalizer, tucked away: one vertical slider per octave band.
    let eq_row = GtkBox::builder()
        .orientation(Orientation::Horizontal)
        .spacing(6)
        .homogeneous(true)
        .build();
    for (band, scale) in sliders.iter().enumerate() {
        let column = GtkBox::builder()
            .orientation(Orientation::Vertical)
            .spacing(4)
            .build();
        column.append(scale);
        column.append(
            &Label::builder()
                .label(noise::band_label(band))
                .css_classes(["caption"])
                .build(),
        );
        eq_row.append(&column);
    }
    let axis_hint = Label::builder()
        .label("Band levels in dB (Hz below). Levels are relative; loudness is set by Volume.")
        .wrap(true)
        .css_classes(["dim-label", "caption"])
        .build();
    let eq_content = GtkBox::builder()
        .orientation(Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .build();
    eq_content.append(&eq_row);
    eq_content.append(&axis_hint);
    let eq_expander = Expander::builder()
        .label("Custom equalizer")
        .expanded(settings.window.eq_expanded)
        .child(&eq_content)
        .build();
    root.append(&eq_expander);

    let eq_expander_for_close = eq_expander.clone();
    let window = ApplicationWindow::builder()
        .application(app)
        .title("Noise Generator")
        .maximized(settings.window.maximized)
        .child(&root)
        .build();
    if let Some((width, height)) = settings.window.size {
        window.set_default_size(width, height);
    }
    {
        let player = player.clone();
        let eq_expander = eq_expander_for_close;
        window.connect_close_request(move |window| {
            // GTK keeps the default size in step with the unmaximized size,
            // so a maximized window still restores to where it was.
            let (width, height) = window.default_size();
            let settings = Settings {
                setting: player.setting(),
                preset: player.current(),
                volume: player.volume(),
                window: WindowState {
                    size: (width > 0 && height > 0).then_some((width, height)),
                    maximized: window.is_maximized(),
                    eq_expanded: eq_expander.is_expanded(),
                },
            };
            if let Err(err) = settings.save() {
                eprintln!("failed to save settings: {err}");
            }
            glib::Propagation::Proceed
        });
    }
    // Collapsing the equalizer gives its space back: drop the saved height,
    // so the window shrinks to fit instead of keeping an empty gap.
    eq_expander.connect_expanded_notify(glib::clone!(
        #[weak]
        window,
        move |expander| {
            if !expander.is_expanded() && !window.is_maximized() {
                window.set_default_size(window.width(), -1);
            }
        }
    ));
    // Media keys and shell media controls. The name is released at exit.
    mpris::start(&window, player);
    window.present();
}

/// The "My Presets" popover: a name entry with Save, and a list of saved
/// presets that load on click and can be deleted.
struct PresetMenu {
    player: Rc<Player>,
    popover: Popover,
    entry: Entry,
    save: Button,
    list: ListBox,
    /// The preset whose row is currently being renamed, if any.
    editing: RefCell<Option<String>>,
}

impl PresetMenu {
    fn build(player: Rc<Player>) -> MenuButton {
        let entry = Entry::builder()
            .placeholder_text("Preset name")
            .hexpand(true)
            .build();
        let save = Button::builder()
            .label("Save")
            .css_classes(["suggested-action"])
            .build();
        let save_row = GtkBox::builder()
            .orientation(Orientation::Horizontal)
            .css_classes(["linked"])
            .build();
        save_row.append(&entry);
        save_row.append(&save);

        let list = ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .build();
        list.set_placeholder(Some(
            &Label::builder()
                .label("No saved presets yet")
                .css_classes(["dim-label"])
                .margin_top(12)
                .margin_bottom(12)
                .build(),
        ));
        let scroller = ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(260)
            .propagate_natural_height(true)
            .child(&list)
            .build();

        let content = GtkBox::builder()
            .orientation(Orientation::Vertical)
            .spacing(8)
            .width_request(260)
            .build();
        content.append(&save_row);
        content.append(&gtk::Separator::new(Orientation::Horizontal));
        content.append(&scroller);

        let popover = Popover::builder().child(&content).build();
        let menu = Rc::new(PresetMenu {
            player,
            popover: popover.clone(),
            entry: entry.clone(),
            save: save.clone(),
            list,
            editing: RefCell::new(None),
        });

        // These closures and the widgets form an Rc cycle, which is fine:
        // the menu should live exactly as long as the window does.
        let m = menu.clone();
        save.connect_clicked(move |_| m.save_current());
        let m = menu.clone();
        entry.connect_activate(move |_| m.save_current());
        let m = menu.clone();
        entry.connect_changed(move |_| m.update_save_button());
        let m = menu.clone();
        popover.connect_show(move |_| {
            // Drop any rename left half-finished when the popover last closed.
            m.set_editing(None);
            m.entry.grab_focus();
        });
        menu.refresh();

        MenuButton::builder()
            .label("My Presets")
            .popover(&popover)
            .tooltip_text("Save the current sound as a preset, or load one")
            .build()
    }

    fn name(&self) -> String {
        self.entry.text().trim().to_string()
    }

    fn update_save_button(&self) {
        let name = self.name();
        self.save.set_sensitive(user_presets::is_valid_name(&name));
        self.save
            .set_label(if self.player.library().get(&name).is_some() {
                "Overwrite"
            } else {
                "Save"
            });
    }

    fn save_current(self: &Rc<Self>) {
        let name = self.name();
        if !user_presets::is_valid_name(&name) {
            return;
        }
        match self.player.library().save(&name, &self.player.setting()) {
            Ok(()) => self.player.mark_current(Some(PresetRef::User(name))),
            Err(err) => eprintln!("failed to save preset {name:?}: {err}"),
        }
        self.refresh();
    }

    fn load(&self, name: &str) {
        if self.player.apply(PresetRef::User(name.to_string())) {
            // Prefill the name so tweaking and saving again overwrites it.
            self.entry.set_text(name);
            self.popover.popdown();
        }
    }

    fn delete(self: &Rc<Self>, name: &str) {
        match self.player.library().delete(name) {
            Ok(()) => self.player.preset_deleted(name),
            Err(err) => eprintln!("failed to delete preset {name:?}: {err}"),
        }
        self.refresh();
    }

    /// Shows the inline rename editor on `name`'s row, or on none.
    fn set_editing(self: &Rc<Self>, name: Option<&str>) {
        self.editing.replace(name.map(str::to_string));
        self.refresh();
    }

    fn commit_rename(self: &Rc<Self>, old: &str, field: &Entry, error: &Label) {
        let new = field.text().trim().to_string();
        match self.player.library().rename(old, &new) {
            Ok(()) => {
                self.player.preset_renamed(old, &new);
                // Keep the save field pointing at the preset under its new name.
                if self.name() == old {
                    self.entry.set_text(&new);
                }
                self.set_editing(None);
            }
            Err(err) => {
                field.add_css_class("error");
                error.set_label(&err.to_string());
                error.set_visible(true);
            }
        }
    }

    fn refresh(self: &Rc<Self>) {
        self.list.remove_all();
        let editing = self.editing.borrow().clone();
        for name in self.player.library().names() {
            if editing.as_deref() == Some(name.as_str()) {
                self.append_rename_row(name);
            } else {
                self.append_preset_row(name);
            }
        }
        self.update_save_button();
    }

    fn append_preset_row(self: &Rc<Self>, name: String) {
        let load = Button::builder()
            .child(
                &Label::builder()
                    .label(&name)
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .build(),
            )
            .hexpand(true)
            .css_classes(["flat"])
            .build();
        let rename = Button::builder()
            .icon_name("document-edit-symbolic")
            .tooltip_text("Rename preset")
            .css_classes(["flat"])
            .build();
        let delete = Button::builder()
            .icon_name("user-trash-symbolic")
            .tooltip_text("Delete preset")
            .css_classes(["flat"])
            .build();

        // Rows are rebuilt on every refresh, dropping these closures.
        let (m, n) = (self.clone(), name.clone());
        load.connect_clicked(move |_| m.load(&n));
        let (m, n) = (self.clone(), name.clone());
        rename.connect_clicked(move |_| m.set_editing(Some(&n)));
        let m = self.clone();
        delete.connect_clicked(move |_| m.delete(&name));

        let row = GtkBox::builder()
            .orientation(Orientation::Horizontal)
            .build();
        row.append(&load);
        row.append(&rename);
        row.append(&delete);
        self.list.append(&row);
    }

    /// Inline editor: [name field][✓][✗], with an error line shown on failure.
    fn append_rename_row(self: &Rc<Self>, name: String) {
        let field = Entry::builder().text(&name).hexpand(true).build();
        let confirm = Button::builder()
            .icon_name("object-select-symbolic")
            .tooltip_text("Rename")
            .build();
        let cancel = Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text("Cancel")
            .build();
        let error = Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .css_classes(["error", "caption"])
            .build();

        let m = self.clone();
        let (n, f, e) = (name.clone(), field.clone(), error.clone());
        confirm.connect_clicked(move |_| m.commit_rename(&n, &f, &e));
        let m = self.clone();
        let e = error.clone();
        field.connect_activate(move |f| m.commit_rename(&name, f, &e));
        let e = error.clone();
        field.connect_changed(move |f| {
            f.remove_css_class("error");
            e.set_visible(false);
        });
        let m = self.clone();
        cancel.connect_clicked(move |_| m.set_editing(None));

        let controls = GtkBox::builder()
            .orientation(Orientation::Horizontal)
            .css_classes(["linked"])
            .build();
        controls.append(&field);
        controls.append(&confirm);
        controls.append(&cancel);
        let row = GtkBox::builder()
            .orientation(Orientation::Vertical)
            .spacing(4)
            .margin_top(2)
            .margin_bottom(2)
            .build();
        row.append(&controls);
        row.append(&error);
        self.list.append(&row);
        // GTK selects an entry's text when it takes focus, so typing replaces it.
        field.grab_focus();
    }
}
