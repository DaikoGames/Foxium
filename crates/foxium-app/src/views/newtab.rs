//! The Foxium new-tab view.
//!
//! This is a GTK view, not a web page. A page would need a script bridge back
//! into the browser to add or remove a shortcut, and Servo 0.8 has no such
//! bridge; a GTK view is fully interactive and keeps the design tokens. The
//! view sits in the page area and the engine window is hidden while it is
//! shown ([`crate::store`] keeps the tiles).
//!
//! What works here: every tile navigates, a tile can be removed, and a new
//! shortcut can be added with a name and a URL. Nothing is a mockup.

use std::rc::Rc;

use gtk4::prelude::*;

use crate::brand;
use crate::chrome::widgets;
use crate::store::newtab::{Shortcut, Shortcuts};

/// What the new-tab view asks the browser to do.
#[derive(Clone)]
pub struct Actions {
    /// Open a URL in the active tab.
    pub open: Rc<dyn Fn(String)>,
    /// Add a shortcut with this name and URL.
    pub add: Rc<dyn Fn(String, String)>,
    /// Remove the shortcut with this id.
    pub remove: Rc<dyn Fn(u64)>,
}

pub struct NewTabView {
    pub root: gtk4::Box,
    tiles: gtk4::FlowBox,
    empty: gtk4::Label,
    actions: Actions,
}

impl NewTabView {
    pub fn new(actions: Actions) -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.add_css_class("newtab");
        root.set_vexpand(true);
        root.set_hexpand(true);
        root.set_valign(gtk4::Align::Fill);

        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        column.set_halign(gtk4::Align::Center);
        column.set_valign(gtk4::Align::Center);
        column.set_vexpand(true);
        column.set_margin_top(48);
        column.set_margin_bottom(48);

        let logo = brand::logo(84);
        logo.set_halign(gtk4::Align::Center);
        logo.add_css_class("newtab-logo");

        let title = widgets::label("Foxium", "newtab-title");
        title.set_halign(gtk4::Align::Center);

        let subtitle = widgets::label(
            "Type an address to go there, or a phrase to search.",
            "newtab-sub",
        );
        subtitle.set_halign(gtk4::Align::Center);

        let tiles = gtk4::FlowBox::new();
        tiles.set_selection_mode(gtk4::SelectionMode::None);
        tiles.set_column_spacing(14);
        tiles.set_row_spacing(14);
        tiles.set_max_children_per_line(5);
        tiles.set_min_children_per_line(1);
        tiles.set_homogeneous(true);
        tiles.set_halign(gtk4::Align::Center);
        tiles.set_margin_top(22);

        let empty = widgets::label(
            "No shortcuts yet. Add one below.",
            "newtab-sub",
        );
        empty.set_halign(gtk4::Align::Center);

        let add = gtk4::Button::with_label("Add shortcut");
        add.add_css_class("newtab-add");
        add.set_halign(gtk4::Align::Center);
        add.set_margin_top(18);

        let hint = widgets::label(
            "Shortcuts are local to this profile. Ctrl+L focuses the address bar.",
            "newtab-hint",
        );
        hint.set_halign(gtk4::Align::Center);
        hint.set_margin_top(26);

        column.append(&logo);
        column.append(&title);
        column.append(&subtitle);
        column.append(&tiles);
        column.append(&empty);
        column.append(&add);
        column.append(&hint);
        root.append(&column);

        let view = Self {
            root,
            tiles,
            empty,
            actions,
        };

        let view_actions = view.actions.clone();
        let view_tiles = view.tiles.clone();
        add.connect_clicked(move |button| {
            let parent = button
                .root()
                .and_then(|root| root.downcast::<gtk4::Window>().ok());
            let actions = view_actions.clone();
            let tiles = view_tiles.clone();
            add_dialog(parent.as_ref(), move |title, url| {
                (actions.add)(title, url);
                // The caller rebuilds the tiles through `set_shortcuts`.
                let _ = &tiles;
            });
        });

        view
    }

    /// Rebuilds the tiles from the store.
    pub fn set_shortcuts(&self, shortcuts: &Shortcuts) {
        while let Some(child) = self.tiles.first_child() {
            self.tiles.remove(&child);
        }
        self.empty.set_visible(shortcuts.items.is_empty());

        for item in &shortcuts.items {
            self.tiles.append(&self.tile(item));
        }
    }

    fn tile(&self, item: &Shortcut) -> gtk4::Box {
        let holder = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        holder.add_css_class("tile-holder");

        let open = gtk4::Button::new();
        open.add_css_class("tile");
        open.set_tooltip_text(Some(&item.url));

        let face = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        face.set_halign(gtk4::Align::Center);
        face.set_valign(gtk4::Align::Center);
        face.set_margin_top(10);
        face.set_margin_bottom(10);

        let letter = widgets::label(&Shortcuts::initial(&item.title), "tile-letter");
        letter.set_halign(gtk4::Align::Center);
        letter.set_size_request(34, 34);

        let name = widgets::label(&item.title, "tile-name");
        name.set_halign(gtk4::Align::Center);
        name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        name.set_width_chars(10);
        name.set_max_width_chars(12);

        face.append(&letter);
        face.append(&name);
        open.set_child(Some(&face));

        let actions = self.actions.clone();
        let url = item.url.clone();
        open.connect_clicked(move |_| (actions.open)(url.clone()));

        let remove = widgets::icon_button_sized("window-close-symbolic", "Remove this shortcut", 10);
        remove.add_css_class("tile-remove");
        remove.set_halign(gtk4::Align::End);
        remove.set_valign(gtk4::Align::Start);
        remove.set_margin_top(4);
        remove.set_margin_end(4);
        let actions = self.actions.clone();
        let id = item.id;
        remove.connect_clicked(move |_| (actions.remove)(id));

        // The close button sits in the corner of the tile, not under it.
        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&open));
        overlay.add_overlay(&remove);
        holder.append(&overlay);
        holder
    }
}

/// A small dialog that adds one shortcut.
fn add_dialog(parent: Option<&gtk4::Window>, done: impl Fn(String, String) + 'static) {
    let window = gtk4::Window::builder()
        .title("Add a shortcut")
        .default_width(430)
        .resizable(false)
        .modal(true)
        .build();
    if let Some(parent) = parent {
        window.set_transient_for(Some(parent));
    }
    window.add_css_class("newtab-dialog");

    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    window.set_titlebar(Some(&header));

    let body = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(18);
    body.set_margin_end(18);

    let name_label = widgets::label("Name", "settings-label");
    let name = gtk4::Entry::builder()
        .placeholder_text("Servo")
        .build();
    let url_label = widgets::label("Address", "settings-label");
    let url = gtk4::Entry::builder()
        .placeholder_text("https://servo.org/")
        .build();

    let note = widgets::label(
        "An address without a scheme gets https://",
        "settings-note",
    );

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    buttons.set_margin_top(8);
    let cancel = gtk4::Button::with_label("Cancel");
    let save = gtk4::Button::with_label("Add");
    save.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&save);

    body.append(&name_label);
    body.append(&name);
    body.append(&url_label);
    body.append(&url);
    body.append(&note);
    body.append(&buttons);
    window.set_child(Some(&body));

    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        let window = window.clone();
        let done = std::rc::Rc::new(done);
        let name = name.clone();
        let url = url.clone();
        save.connect_clicked(move |_| {
            let url_text = url.text().to_string();
            if url_text.trim().is_empty() {
                return;
            }
            let title = name.text().to_string();
            done(title, url_text);
            window.close();
        });
    }
    {
        let window = window.clone();
        let save = save.clone();
        url.connect_activate(move |_| save.emit_clicked());
        let window_keys = window.clone();
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk4::gdk::Key::Escape {
                window_keys.close();
                return gtk4::glib::Propagation::Stop;
            }
            gtk4::glib::Propagation::Proceed
        });
        window.add_controller(keys);
    }

    if let Some(application) = parent.and_then(|parent| parent.application()) {
        window.set_application(Some(&application));
    }
    name.grab_focus();
    window.present();
}
