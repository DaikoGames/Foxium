//! The downloads window.
//!
//! The list is read from the shared store on a short timer, so a running
//! download shows its progress without the window owning the worker thread.
//! Every state comes from the downloader: nothing is invented here.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;

use crate::chrome::widgets;
use crate::store::Profile;
use crate::store::downloads::{Downloads, State};
use crate::views::format_time;

/// What the window needs from the browser.
#[derive(Clone)]
pub struct Actions {
    /// Start a download for this URL.
    pub start: Rc<dyn Fn(String)>,
    /// Cancel the download with this id.
    pub cancel: Rc<dyn Fn(u64)>,
    /// Show the file in its folder.
    pub show_in_folder: Rc<dyn Fn(String)>,
    /// The store changed on disk: save it.
    pub changed: Rc<dyn Fn()>,
}

struct Ui {
    window: gtk4::Window,
    store: Rc<RefCell<Downloads>>,
    profile: Rc<Profile>,
    actions: Actions,
    list: gtk4::ListBox,
    status: gtk4::Label,
    ids: RefCell<Vec<u64>>,
    last_signature: RefCell<String>,
}

pub fn open(
    parent: &gtk4::ApplicationWindow,
    store: Rc<RefCell<Downloads>>,
    profile: Rc<Profile>,
    actions: Actions,
) {
    let window = gtk4::Window::builder()
        .title("Downloads")
        .transient_for(parent)
        .default_width(820)
        .default_height(560)
        .build();
    window.add_css_class("list-window");

    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    window.set_titlebar(Some(&header));

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);

    let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    bar.add_css_class("list-toolbar");
    let new_download = gtk4::Button::with_label("New download…");
    let cancel = gtk4::Button::with_label("Cancel");
    let folder = gtk4::Button::with_label("Show in folder");
    let remove = gtk4::Button::with_label("Remove");
    let clear = gtk4::Button::with_label("Clear finished");
    for button in [&new_download, &cancel, &folder, &remove, &clear] {
        bar.append(button);
    }
    root.append(&bar);

    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::Single);
    // Select on one click; a double click opens the finished file.
    list.set_activate_on_single_click(false);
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
        window: window.clone(),
        store,
        profile,
        actions,
        list: list.clone(),
        status: status.clone(),
        ids: RefCell::new(Vec::new()),
        last_signature: RefCell::new(String::new()),
    });
    ui.refresh();

    {
        let ui = ui.clone();
        let parent = parent.clone();
        new_download.connect_clicked(move |_| {
            let ui = ui.clone();
            ask_url(&parent, move |url| (ui.actions.start)(url));
        });
    }
    {
        let ui = ui.clone();
        cancel.connect_clicked(move |_| match ui.selected() {
            Some(id) => {
                let running = ui
                    .store
                    .borrow()
                    .get(id)
                    .map(|record| record.state == State::Running)
                    .unwrap_or(false);
                if running {
                    (ui.actions.cancel)(id);
                    ui.status.set_text("Cancelling…");
                } else {
                    ui.status.set_text("That download is not running");
                }
            }
            None => ui.status.set_text("Select a download first"),
        });
    }
    {
        let ui = ui.clone();
        folder.connect_clicked(move |_| match ui.selected() {
            Some(id) => {
                if let Some(record) = ui.store.borrow().get(id) {
                    (ui.actions.show_in_folder)(record.path.clone());
                }
            }
            None => ui.status.set_text("Select a download first"),
        });
    }
    {
        let ui = ui.clone();
        remove.connect_clicked(move |_| match ui.selected() {
            Some(id) => {
                let running = ui
                    .store
                    .borrow()
                    .get(id)
                    .map(|record| record.state == State::Running)
                    .unwrap_or(false);
                if running {
                    ui.status
                        .set_text("Cancel the download before removing it");
                    return;
                }
                ui.store.borrow_mut().remove(id);
                ui.save();
                ui.status.set_text("Record removed; the file is untouched");
            }
            None => ui.status.set_text("Select a download first"),
        });
    }
    {
        let ui = ui.clone();
        clear.connect_clicked(move |_| {
            let removed = ui.store.borrow_mut().clear_finished();
            ui.save();
            ui.status
                .set_text(&format!("Removed {removed} finished records"));
        });
    }
    {
        // Progress has no event of its own: the store is polled. 400 ms is
        // invisible to the eye and costs nothing for a short list.
        let ui = ui.clone();
        glib::timeout_add_local(Duration::from_millis(400), move || {
            if !ui.window.is_visible() {
                return glib::ControlFlow::Continue;
            }
            ui.refresh_if_changed();
            glib::ControlFlow::Continue
        });
    }
    {
        let closer = window.clone();
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk4::gdk::Key::Escape {
                closer.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);
    }

    if let Some(application) = parent.application() {
        window.set_application(Some(&application));
    }
    window.present();
}

impl Ui {
    fn signature(&self) -> String {
        let store = self.store.borrow();
        store
            .records
            .iter()
            .map(|record| {
                format!(
                    "{}:{}:{}:{:?}:{}",
                    record.id, record.received, record.total.unwrap_or(0),
                    record.state, record.error.as_deref().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    fn refresh_if_changed(self: &Rc<Self>) {
        if *self.last_signature.borrow() != self.signature() {
            self.refresh();
        }
    }

    fn refresh(self: &Rc<Self>) {
        // Progress ticks rebuild the rows; keep the user's selection so a
        // running download stays selected while its numbers change.
        let keep = self.selected();
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }

        let records: Vec<_> = self.store.borrow().records.iter().rev().cloned().collect();
        let mut ids = self.ids.borrow_mut();
        ids.clear();
        for record in &records {
            ids.push(record.id);

            let line = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
            line.add_css_class("list-row");
            let name = widgets::label(&record.name, "list-title");
            name.set_xalign(0.0);
            name.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            line.append(&name);
            let source = widgets::label(&record.url, "list-sub");
            source.set_xalign(0.0);
            source.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            line.append(&source);

            let progress = gtk4::ProgressBar::new();
            progress.set_show_text(true);
            progress.add_css_class("download-progress");
            match record.fraction() {
                Some(fraction) => {
                    progress.set_fraction(fraction);
                    progress.set_text(Some(&format!(
                        "{} of {}",
                        bytes(record.received),
                        bytes(record.total.unwrap_or(0))
                    )));
                }
                None => {
                    progress.pulse();
                    progress.set_text(Some(&format!("{} so far", bytes(record.received))));
                }
            }
            line.append(&progress);

            let note = match record.state {
                State::Running => format!(
                    "{} · started {} UTC",
                    record.state.label(),
                    format_time(record.started)
                ),
                State::Done => format!(
                    "{} · {} · {} UTC",
                    record.state.label(),
                    bytes(record.received),
                    format_time(record.started)
                ),
                State::Failed => format!(
                    "Failed: {}",
                    record.error.as_deref().unwrap_or("the reason is unknown")
                ),
                State::Cancelled => "Cancelled by you".to_string(),
            };
            let state = widgets::label(&note, "list-sub");
            state.set_xalign(0.0);
            state.set_wrap(true);
            line.append(&state);

            let row = gtk4::ListBoxRow::new();
            row.set_child(Some(&line));
            row.set_tooltip_text(Some(&record.path));
            self.list.append(&row);
        }

        let position = keep.and_then(|id| ids.iter().position(|candidate| *candidate == id));
        drop(ids);
        if let Some(position) = position {
            if let Some(row) = self.list.row_at_index(position as i32) {
                self.list.select_row(Some(&row));
            }
        }

        *self.last_signature.borrow_mut() = self.signature();
        let store = self.store.borrow();
        self.status.set_text(&format!(
            "{} downloads · {} running · files go to {}",
            store.records.len(),
            store.running(),
            self.profile_download_dir()
        ));
    }

    fn profile_download_dir(&self) -> String {
        // The directory comes from settings; the store only holds paths.
        self.store
            .borrow()
            .records
            .last()
            .map(|record| {
                std::path::Path::new(&record.path)
                    .parent()
                    .map(|parent| parent.display().to_string())
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }

    fn selected(&self) -> Option<u64> {
        let index = self.list.selected_row()?.index() as usize;
        self.ids.borrow().get(index).copied()
    }

    fn save(self: &Rc<Self>) {
        match self.store.borrow().save(&self.profile) {
            Ok(()) => {}
            Err(error) => self
                .status
                .set_text(&format!("Could not save downloads: {error}")),
        }
        (self.actions.changed)();
        self.refresh();
    }
}

/// `1.2 MB`, `820 bytes`: a size a person can read.
pub fn bytes(count: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if count < 1024 {
        return format!("{count} bytes");
    }
    let mut value = count as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Asks for a URL and hands it to `done`.
fn ask_url(parent: &gtk4::ApplicationWindow, done: impl Fn(String) + 'static) {
    let window = gtk4::Window::builder()
        .title("New download")
        .transient_for(parent)
        .modal(true)
        .default_width(480)
        .resizable(false)
        .build();
    window.add_css_class("list-dialog");
    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    window.set_titlebar(Some(&header));

    let body = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(18);
    body.set_margin_end(18);
    body.append(&widgets::label("Address of the file", "settings-label"));
    let entry = gtk4::Entry::builder()
        .placeholder_text("https://example.org/file.zip")
        .build();
    body.append(&entry);
    body.append(&widgets::label(
        "The file goes to the download directory in Settings.",
        "settings-note",
    ));

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    let cancel = gtk4::Button::with_label("Cancel");
    let start = gtk4::Button::with_label("Download");
    start.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&start);
    body.append(&buttons);
    window.set_child(Some(&body));

    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        let window = window.clone();
        let done = Rc::new(done);
        let entry = entry.clone();
        start.connect_clicked(move |_| {
            let url = entry.text().trim().to_string();
            if url.is_empty() {
                return;
            }
            done(url);
            window.close();
        });
    }
    {
        let start = start.clone();
        entry.connect_activate(move |_| start.emit_clicked());
    }
    window.present();
    entry.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::bytes;

    #[test]
    fn sizes_are_readable() {
        assert_eq!(bytes(0), "0 bytes");
        assert_eq!(bytes(1023), "1023 bytes");
        assert_eq!(bytes(1024), "1.0 KB");
        assert_eq!(bytes(1024 * 1024), "1.0 MB");
        assert_eq!(bytes(3 * 1024 * 1024 + 512 * 1024), "3.5 MB");
    }
}
