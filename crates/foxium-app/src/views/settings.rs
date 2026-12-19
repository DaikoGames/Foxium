//! The settings window.
//!
//! Every control writes one real field of [`Settings`] and hands the new value
//! to the caller, which saves it and applies it at once. Nothing here is a
//! placeholder: a row that cannot change behaviour is not shown.
//!
//! The window is not modal, so the user can compare a setting with the page
//! behind it. It is transient, so it stays with its browser window.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::gio::prelude::FileExt;
use gtk4::prelude::*;

use crate::store::settings::{Density, SearchEngine, Settings, Startup, ThemeChoice};

/// What the window needs from the browser.
#[derive(Clone)]
pub struct Actions {
    /// Called after every change, with the new settings. The app saves them.
    pub on_change: Rc<dyn Fn(Settings)>,
    /// Clears history; returns how many visits were removed.
    pub clear_history: Rc<dyn Fn() -> usize>,
    /// Clears finished download records; returns how many were removed.
    pub clear_downloads: Rc<dyn Fn() -> usize>,
    /// Opens the Extension Manager (G5).
    pub manage_extensions: Rc<dyn Fn()>,
}

/// Opens the settings window for `settings` and presents it.
pub fn open(parent: &gtk4::ApplicationWindow, settings: Settings, actions: Actions) {
    let window = gtk4::Window::builder()
        .transient_for(parent)
        .title("Settings")
        .default_width(680)
        .default_height(660)
        .build();
    window.add_css_class("settings-window");

    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    header.set_show_title_buttons(true);
    header.set_title_widget(Some(&gtk4::Label::new(Some("Settings"))));
    window.set_titlebar(Some(&header));

    // The live value. Every control reads and writes this copy, and the app
    // receives a snapshot after each change.
    let current = Rc::new(RefCell::new(settings));
    // True while the window is being built, so filling the widgets does not
    // look like a user change and does not write the file six times.
    let building = Rc::new(Cell::new(true));

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 20);
    root.set_margin_top(20);
    root.set_margin_bottom(24);
    root.set_margin_start(26);
    root.set_margin_end(26);

    root.append(&general(&window, &current, &building, &actions));
    root.append(&separator());
    root.append(&search(&current, &building, &actions));
    root.append(&separator());
    root.append(&appearance(&current, &building, &actions));
    root.append(&separator());
    root.append(&privacy(&current, &building, &actions));

    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .child(&root)
        .build();
    window.set_child(Some(&scrolled));

    // Escape closes, like any dialog.
    let keys = gtk4::EventControllerKey::new();
    let escape = window.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk4::gdk::Key::Escape {
            escape.close();
            return gtk4::glib::Propagation::Stop;
        }
        gtk4::glib::Propagation::Proceed
    });
    window.add_controller(keys);

    building.set(false);
    window.present();
}

/// Hands one change to the app. Ignored while the window is being built.
fn commit(
    current: &Rc<RefCell<Settings>>,
    building: &Rc<Cell<bool>>,
    actions: &Actions,
    update: impl FnOnce(&mut Settings),
) {
    if building.get() {
        return;
    }
    let snapshot = {
        let mut settings = current.borrow_mut();
        update(&mut settings);
        settings.clone()
    };
    (actions.on_change)(snapshot);
}

// --------------------------------------------------------------- sections

fn general(
    window: &gtk4::Window,
    current: &Rc<RefCell<Settings>>,
    building: &Rc<Cell<bool>>,
    actions: &Actions,
) -> gtk4::Box {
    let section = section("General");

    let homepage = gtk4::Entry::builder()
        .placeholder_text("Leave empty to use the new tab page")
        .hexpand(true)
        .text(current.borrow().homepage.clone())
        .build();
    homepage.add_css_class("settings-entry");
    {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        homepage.connect_changed(move |entry| {
            let text = entry.text().to_string();
            commit(&current, &building, &actions, |settings| {
                settings.homepage = text.clone();
            });
        });
    }
    section.append(&row("Homepage", &homepage));
    section.append(&note(
        "The Home button and the homepage startup option use this address.",
    ));

    let startup = gtk4::DropDown::from_strings(
        &Startup::ALL.map(|option| option.label()),
    );
    startup.set_selected(
        Startup::ALL
            .iter()
            .position(|option| *option == current.borrow().startup)
            .unwrap_or(0) as u32,
    );
    {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        startup.connect_selected_notify(move |dropdown| {
            let selected = Startup::ALL
                .get(dropdown.selected() as usize)
                .copied()
                .unwrap_or(Startup::NewTab);
            commit(&current, &building, &actions, |settings| {
                settings.startup = selected;
            });
        });
    }
    section.append(&row("Startup", &startup));

    let manage = gtk4::Button::with_label("Manage extensions");
    {
        let actions = actions.clone();
        manage.connect_clicked(move |_| (actions.manage_extensions)());
    }
    section.append(&row("Extensions", &manage));
    section.append(&note(
        "Install, enable, disable and remove local extensions. Extensions are stored in the Foxium profile and stay installed after a restart.",
    ));

    let keep = gtk4::Switch::new();
    keep.set_active(current.borrow().keep_extensions);
    keep.set_valign(gtk4::Align::Center);
    {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        keep.connect_state_set(move |_, on| {
            commit(&current, &building, &actions, |settings| {
                settings.keep_extensions = on;
            });
            gtk4::glib::Propagation::Proceed
        });
    }
    section.append(&row("Keep extensions after a restart", &keep));
    section.append(&note(
        "Turn this off to try an extension for one session. It is not listed at the next start. Turning this on again brings the saved ones back at the start after that.",
    ));

    let directory = gtk4::Entry::builder()
        .hexpand(true)
        .text(current.borrow().download_dir.clone())
        .build();
    directory.add_css_class("settings-entry");
    {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        directory.connect_changed(move |entry| {
            let text = entry.text().to_string();
            commit(&current, &building, &actions, |settings| {
                settings.download_dir = text.clone();
            });
        });
    }
    let browse = gtk4::Button::with_label("Browse…");
    browse.add_css_class("settings-browse");
    {
        let window = window.clone();
        let directory = directory.clone();
        browse.connect_clicked(move |_| {
            choose_directory(&window, &directory);
        });
    }
    let directory_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    directory_row.add_css_class("settings-row");
    let directory_label = gtk4::Label::new(Some("Download directory"));
    directory_label.add_css_class("settings-label");
    directory_label.set_hexpand(true);
    directory_label.set_xalign(0.0);
    directory_row.append(&directory_label);
    directory_row.append(&directory);
    directory_row.append(&browse);
    section.append(&directory_row);
    section.append(&note(
        "Downloads are written here. A duplicate name gets a number; no file is overwritten.",
    ));

    section
}

fn search(
    current: &Rc<RefCell<Settings>>,
    building: &Rc<Cell<bool>>,
    actions: &Actions,
) -> gtk4::Box {
    let section = section("Search");

    let engine = gtk4::DropDown::from_strings(
        &SearchEngine::ALL.map(|option| option.label()),
    );
    engine.set_selected(
        SearchEngine::ALL
            .iter()
            .position(|option| *option == current.borrow().search_engine)
            .unwrap_or(0) as u32,
    );

    let template = gtk4::Entry::builder()
        .placeholder_text("https://search.example/?q={query}")
        .hexpand(true)
        .text(current.borrow().search_template.clone())
        .build();
    template.add_css_class("settings-entry");
    template.set_sensitive(current.borrow().search_engine == SearchEngine::Custom);

    let preview = gtk4::Label::new(None);
    preview.add_css_class("settings-note");
    preview.set_xalign(0.0);
    preview.set_selectable(true);
    preview.set_wrap(true);

    preview.set_text(&format!(
        "A search for “foxium” goes to: {}",
        current.borrow().search_url("foxium")
    ));

    {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        let template = template.clone();
        let preview = preview.clone();
        engine.connect_selected_notify(move |dropdown| {
            let selected = SearchEngine::ALL
                .get(dropdown.selected() as usize)
                .copied()
                .unwrap_or(SearchEngine::DuckDuckGo);
            // A custom template starts from the engine the user just left, so
            // the field never opens empty.
            let seed = if selected == SearchEngine::Custom
                && current.borrow().search_template.trim().is_empty()
            {
                Some(current.borrow().search_template().to_string())
            } else {
                None
            };
            template.set_sensitive(selected == SearchEngine::Custom);
            if let Some(seed) = &seed {
                template.set_text(seed);
            }
            commit(&current, &building, &actions, |settings| {
                settings.search_engine = selected;
                if let Some(seed) = &seed {
                    settings.search_template = seed.clone();
                }
            });
            preview.set_text(&format!(
                "A search for “foxium” goes to: {}",
                current.borrow().search_url("foxium")
            ));
        });
    }

    {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        let preview = preview.clone();
        template.connect_changed(move |entry| {
            let text = entry.text().to_string();
            commit(&current, &building, &actions, |settings| {
                settings.search_template = text.clone();
            });
            preview.set_text(&format!(
                "A search for “foxium” goes to: {}",
                current.borrow().search_url("foxium")
            ));
        });
    }

    section.append(&row("Default search engine", &engine));
    section.append(&row("Search URL template", &template));
    section.append(&note(
        "The template is used when the engine is “Custom template” and must contain {query}.",
    ));
    section.append(&preview);

    section
}

fn appearance(
    current: &Rc<RefCell<Settings>>,
    building: &Rc<Cell<bool>>,
    actions: &Actions,
) -> gtk4::Box {
    let section = section("Appearance");

    let theme_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    theme_row.add_css_class("settings-row");
    let theme_label = gtk4::Label::new(Some("Theme"));
    theme_label.add_css_class("settings-label");
    theme_label.set_hexpand(true);
    theme_label.set_xalign(0.0);
    theme_row.append(&theme_label);

    let mut theme_buttons: Vec<gtk4::ToggleButton> = Vec::new();
    for choice in ThemeChoice::ALL {
        let button = gtk4::ToggleButton::with_label(choice.label());
        button.add_css_class("theme-choice");
        if let Some(first) = theme_buttons.first() {
            button.set_group(Some(first));
        }
        button.set_active(current.borrow().theme == choice);
        theme_row.append(&button);
        theme_buttons.push(button);
    }
    for (button, choice) in theme_buttons.iter().zip(ThemeChoice::ALL) {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        button.connect_toggled(move |button| {
            if !button.is_active() {
                return;
            }
            commit(&current, &building, &actions, |settings| {
                settings.theme = choice;
            });
        });
    }
    section.append(&theme_row);
    section.append(&note(
        "Follow system reads the GTK theme name; it is approximate on GTK 4.14.",
    ));

    let density_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    density_row.add_css_class("settings-row");
    let density_label = gtk4::Label::new(Some("Browser density"));
    density_label.add_css_class("settings-label");
    density_label.set_hexpand(true);
    density_label.set_xalign(0.0);
    density_row.append(&density_label);

    let mut density_buttons: Vec<gtk4::ToggleButton> = Vec::new();
    for choice in Density::ALL {
        let button = gtk4::ToggleButton::with_label(choice.label());
        button.add_css_class("theme-choice");
        if let Some(first) = density_buttons.first() {
            button.set_group(Some(first));
        }
        button.set_active(current.borrow().density == choice);
        density_row.append(&button);
        density_buttons.push(button);
    }
    for (button, choice) in density_buttons.iter().zip(Density::ALL) {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        button.connect_toggled(move |button| {
            if !button.is_active() {
                return;
            }
            commit(&current, &building, &actions, |settings| {
                settings.density = choice;
            });
        });
    }
    section.append(&density_row);

    section
}

fn privacy(
    current: &Rc<RefCell<Settings>>,
    building: &Rc<Cell<bool>>,
    actions: &Actions,
) -> gtk4::Box {
    let section = section("Privacy");

    let days = gtk4::SpinButton::with_range(0.0, 3650.0, 1.0);
    days.set_value(f64::from(current.borrow().history_days));
    days.set_hexpand(false);
    {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        days.connect_value_changed(move |spin| {
            let value = spin.value().max(0.0) as u32;
            commit(&current, &building, &actions, |settings| {
                settings.history_days = value;
            });
        });
    }
    section.append(&row("Keep history for (days)", &days));
    section.append(&note(
        "0 keeps every visit. The limit is applied when history loads and when a page is visited.",
    ));

    let maximum = gtk4::SpinButton::with_range(0.0, 100_000.0, 100.0);
    maximum.set_value(f64::from(current.borrow().history_max));
    {
        let current = current.clone();
        let building = building.clone();
        let actions = actions.clone();
        maximum.connect_value_changed(move |spin| {
            let value = spin.value().max(0.0) as u32;
            commit(&current, &building, &actions, |settings| {
                settings.history_max = value;
            });
        });
    }
    section.append(&row("Maximum history entries", &maximum));
    section.append(&note("0 keeps every visit the age limit allows."));

    let status = gtk4::Label::new(None);
    status.add_css_class("settings-note");
    status.set_xalign(0.0);

    let clear_history = gtk4::Button::with_label("Clear browsing history");
    clear_history.add_css_class("settings-action");
    {
        let actions = actions.clone();
        let status = status.clone();
        clear_history.connect_clicked(move |_| {
            let removed = (actions.clear_history)();
            status.set_text(&count_message(removed, "visit", "visits"));
        });
    }

    let clear_downloads = gtk4::Button::with_label("Clear download list");
    clear_downloads.add_css_class("settings-action");
    {
        let actions = actions.clone();
        let status = status.clone();
        clear_downloads.connect_clicked(move |_| {
            let removed = (actions.clear_downloads)();
            status.set_text(&count_message(removed, "download", "downloads"));
        });
    }

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.add_css_class("settings-row");
    buttons.append(&clear_history);
    buttons.append(&clear_downloads);
    section.append(&buttons);

    let privacy_note = gtk4::Label::new(Some(
        "History and downloads stay on this computer. Clearing history removes the visits; files already downloaded stay where they are.",
    ));
    privacy_note.add_css_class("settings-note");
    privacy_note.set_xalign(0.0);
    privacy_note.set_wrap(true);
    section.append(&privacy_note);
    section.append(&status);

    section
}

// ------------------------------------------------------------------ pieces

fn section(title: &str) -> gtk4::Box {
    let section = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    let header = gtk4::Label::new(Some(title));
    header.add_css_class("settings-section");
    header.set_xalign(0.0);
    section.append(&header);
    section
}

fn row(text: &str, control: &impl IsA<gtk4::Widget>) -> gtk4::Box {
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
    line.add_css_class("settings-row");
    let label = gtk4::Label::new(Some(text));
    label.add_css_class("settings-label");
    label.set_hexpand(true);
    label.set_xalign(0.0);
    line.append(&label);
    line.append(control);
    line
}

fn note(text: &str) -> gtk4::Label {
    let label = gtk4::Label::new(Some(text));
    label.add_css_class("settings-note");
    label.set_xalign(0.0);
    label.set_wrap(true);
    label
}

fn separator() -> gtk4::Separator {
    let separator = gtk4::Separator::new(gtk4::Orientation::Horizontal);
    separator.add_css_class("menu-sep");
    separator
}

fn count_message(count: usize, one: &str, many: &str) -> String {
    match count {
        0 => "Nothing to remove".to_string(),
        1 => format!("Removed 1 {one}"),
        count => format!("Removed {count} {many}"),
    }
}

/// Asks for a directory and writes it into `entry`.
///
/// `FileChooserDialog` is deprecated in GTK 4.10, but the newer `FileDialog`
/// needs the `v4_10` feature this build does not enable. The dialog still works
/// on every GTK 4 version Foxium supports.
#[allow(deprecated)]
fn choose_directory(window: &gtk4::Window, entry: &gtk4::Entry) {
    let dialog = gtk4::FileChooserDialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Choose the download directory")
        .action(gtk4::FileChooserAction::SelectFolder)
        .build();
    dialog.add_button("Cancel", gtk4::ResponseType::Cancel);
    dialog.add_button("Select", gtk4::ResponseType::Accept);

    let entry = entry.clone();
    dialog.connect_response(move |dialog, response| {
        if response == gtk4::ResponseType::Accept {
            if let Some(path) = dialog.file().and_then(|file| file.path()) {
                entry.set_text(&path.to_string_lossy());
            }
        }
        dialog.close();
    });
    dialog.present();
}
