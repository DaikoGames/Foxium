//! The history window.
//!
//! Search, open, remove one entry or clear everything. History lives only in
//! the profile; nothing here talks to the network.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;

use crate::chrome::widgets;
use crate::store::Profile;
use crate::store::history::History;
use crate::views::format_time;

/// What the window needs from the browser.
#[derive(Clone)]
pub struct Actions {
    pub open: Rc<dyn Fn(String)>,
    /// The store changed: save it and tell the settings window.
    pub changed: Rc<dyn Fn()>,
}

struct Ui {
    store: Rc<RefCell<History>>,
    profile: Rc<Profile>,
    actions: Actions,
    list: gtk4::ListBox,
    status: gtk4::Label,
    query: gtk4::SearchEntry,
    /// The visit id of each visible row, in row order.
    ids: RefCell<Vec<u64>>,
}

pub fn open(
    parent: &gtk4::ApplicationWindow,
    store: Rc<RefCell<History>>,
    profile: Rc<Profile>,
    actions: Actions,
) {
    let window = gtk4::Window::builder()
        .title("History")
        .transient_for(parent)
        .default_width(820)
        .default_height(600)
        .build();
    window.add_css_class("list-window");

    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    window.set_titlebar(Some(&header));

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);

    let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    bar.add_css_class("list-toolbar");
    let query = gtk4::SearchEntry::new();
    query.set_placeholder_text(Some("Search history"));
    query.set_hexpand(true);
    let open_button = gtk4::Button::with_label("Open");
    let remove = gtk4::Button::with_label("Remove");
    let clear = gtk4::Button::with_label("Clear all history");
    clear.add_css_class("destructive-action");
    bar.append(&query);
    bar.append(&open_button);
    bar.append(&remove);
    bar.append(&clear);
    root.append(&bar);

    let list = gtk4::ListBox::new();
    // A click selects an entry; a double click opens it, so removing a row
    // never navigates away from the page the user is on.
    list.set_activate_on_single_click(false);
    list.set_selection_mode(gtk4::SelectionMode::Single);
    list.add_css_class("list-rows");
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_child(Some(&list));
    scroll.set_vexpand(true);
    root.append(&scroll);

    let status = widgets::label("", "list-status");
    status.set_halign(gtk4::Align::Start);
    root.append(&status);
    window.set_child(Some(&root));

    let ui = Rc::new(Ui {
        store,
        profile,
        actions,
        list: list.clone(),
        status: status.clone(),
        query: query.clone(),
        ids: RefCell::new(Vec::new()),
    });
    ui.refresh();

    {
        let ui = ui.clone();
        query.connect_search_changed(move |_| ui.refresh());
    }
    {
        let ui = ui.clone();
        open_button.connect_clicked(move |_| {
            let Some(visit) = ui.selected() else {
                ui.status.set_text("Select an entry first");
                return;
            };
            (ui.actions.open)(visit);
        });
    }
    {
        let ui = ui.clone();
        list.connect_row_activated(move |_, _| {
            if let Some(url) = ui.selected() {
                (ui.actions.open)(url);
            }
        });
    }
    {
        let ui = ui.clone();
        remove.connect_clicked(move |_| {
            let Some(index) = ui.list.selected_row() else {
                ui.status.set_text("Select an entry first");
                return;
            };
            let id = ui.ids.borrow().get(index.index() as usize).copied();
            match id {
                Some(id) if ui.store.borrow_mut().remove(id) => {
                    ui.save();
                    ui.status.set_text("Entry removed");
                }
                _ => ui.status.set_text("Select an entry first"),
            }
        });
    }
    {
        let ui = ui.clone();
        clear.connect_clicked(move |_| {
            let removed = ui.store.borrow_mut().clear();
            ui.save();
            ui.status
                .set_text(&format!("Removed {removed} entries from history"));
        });
    }
    {
        let closer = window.clone();
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk4::gdk::Key::Escape {
                closer.close();
                return gtk4::glib::Propagation::Stop;
            }
            gtk4::glib::Propagation::Proceed
        });
        window.add_controller(keys);
    }

    if let Some(application) = parent.application() {
        window.set_application(Some(&application));
    }
    query.grab_focus();
    window.present();
}

impl Ui {
    fn refresh(self: &Rc<Self>) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }

        let query = self.query.text().to_string();
        let visits: Vec<_> = self
            .store
            .borrow()
            .search(&query)
            .into_iter()
            .cloned()
            .collect();

        let mut ids = self.ids.borrow_mut();
        ids.clear();
        for visit in &visits {
            ids.push(visit.id);

            let line = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
            line.add_css_class("list-row");
            let title = widgets::label(
                if visit.title.is_empty() {
                    &visit.url
                } else {
                    &visit.title
                },
                "list-title",
            );
            title.set_xalign(0.0);
            title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            let detail = widgets::label(
                &format!("{}  ·  {}", visit.url, format_time(visit.time)),
                "list-sub",
            );
            detail.set_xalign(0.0);
            detail.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            line.append(&title);
            line.append(&detail);

            let row = gtk4::ListBoxRow::new();
            row.set_child(Some(&line));
            row.set_tooltip_text(Some(&visit.url));
            self.list.append(&row);
        }

        if self.store.borrow().is_empty() {
            self.status
                .set_text("No history yet — pages you visit are recorded here");
            return;
        }
        self.status.set_text(&format!(
            "{} of {} visits{}",
            visits.len(),
            self.store.borrow().len(),
            if query.trim().is_empty() {
                String::new()
            } else {
                format!(" matching “{}”", query.trim())
            }
        ));
    }

    fn selected(&self) -> Option<String> {
        let index = self.list.selected_row()?.index() as usize;
        let ids = self.ids.borrow();
        let id = *ids.get(index)?;
        self.store
            .borrow()
            .visits
            .iter()
            .find(|visit| visit.id == id)
            .map(|visit| visit.url.clone())
    }

    fn save(self: &Rc<Self>) {
        self.refresh();
        match self.store.borrow().save(&self.profile) {
            Ok(()) => {}
            Err(error) => self
                .status
                .set_text(&format!("Could not save history: {error}")),
        }
        (self.actions.changed)();
        self.refresh();
    }
}
