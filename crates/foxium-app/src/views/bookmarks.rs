//! The bookmark manager.
//!
//! One list: a header for each folder, the bookmarks under it. The toolbar acts
//! on the selected row. Every change goes through [`Ui::save`], which writes the
//! store, refreshes the window and asks the browser to refresh the bar and the
//! star. A failed save is shown in the window, never swallowed.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;

use crate::chrome::widgets;
use crate::store::Profile;
use crate::store::bookmarks::Bookmarks;

/// What the manager needs from the browser.
#[derive(Clone)]
pub struct Actions {
    /// A change was made: the bar, the star and the file follow.
    pub changed: Rc<dyn Fn()>,
    /// Open a URL in the active tab.
    pub open: Rc<dyn Fn(String)>,
}

struct Ui {
    window: gtk4::Window,
    store: Rc<RefCell<Bookmarks>>,
    profile: Rc<Profile>,
    actions: Actions,
    list: gtk4::ListBox,
    status: gtk4::Label,
}

pub fn open(
    parent: &gtk4::ApplicationWindow,
    store: Rc<RefCell<Bookmarks>>,
    profile: Rc<Profile>,
    actions: Actions,
) {
    let window = gtk4::Window::builder()
        .title("Bookmarks")
        .transient_for(parent)
        .default_width(760)
        .default_height(560)
        .build();
    window.add_css_class("list-window");

    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    window.set_titlebar(Some(&header));

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);

    let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    bar.add_css_class("list-toolbar");
    let new_folder = gtk4::Button::with_label("New folder");
    let edit = gtk4::Button::with_label("Edit");
    let move_button = gtk4::MenuButton::builder().label("Move to…").build();
    let remove = gtk4::Button::with_label("Remove");
    let open_button = gtk4::Button::with_label("Open");
    bar.append(&new_folder);
    bar.append(&edit);
    bar.append(&move_button);
    bar.append(&remove);
    bar.append(&open_button);
    root.append(&bar);

    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::Single);
    list.add_css_class("list-rows");
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_child(Some(&list));
    scroll.set_vexpand(true);
    root.append(&scroll);

    let status = widgets::label(
        "Select a bookmark to open, edit, move or remove it.",
        "list-status",
    );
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
    });
    ui.refresh();

    {
        let ui = ui.clone();
        new_folder.connect_clicked(move |_| {
            let ui = ui.clone();
            let window = ui.window.clone();
            text_dialog(&window, "New folder", "Name", "", move |name| {
                ui.store.borrow_mut().add_folder(&name);
                ui.save();
            });
        });
    }
    {
        let ui = ui.clone();
        edit.connect_clicked(move |_| ui.edit_selected());
    }
    {
        let ui = ui.clone();
        remove.connect_clicked(move |_| {
            match ui.selected() {
                Some(id) => {
                    ui.store.borrow_mut().remove(id);
                    ui.save();
                }
                None => ui.status.set_text("Select a bookmark first"),
            }
        });
    }
    {
        let ui = ui.clone();
        open_button.connect_clicked(move |_| match ui.selected() {
            Some(id) => {
                if let Some(bookmark) = ui.store.borrow().bookmark(id) {
                    (ui.actions.open)(bookmark.url.clone());
                }
            }
            None => ui.status.set_text("Select a bookmark first"),
        });
    }
    {
        // The move menu lists the bar and every folder, rebuilt on each open.
        let ui = ui.clone();
        let popover = gtk4::Popover::new();
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
        popover.set_child(Some(&column));
        move_button.set_popover(Some(&popover));
        popover.connect_show(move |popover| {
            while let Some(child) = column.first_child() {
                column.remove(&child);
            }
            let Some(id) = ui.selected() else {
                column.append(&widgets::label("Select a bookmark first", "menu-label"));
                return;
            };
            let mut targets: Vec<(Option<u64>, String)> = vec![(None, "Bookmarks bar".into())];
            for folder in &ui.store.borrow().folders {
                targets.push((Some(folder.id), folder.name.clone()));
            }
            for (folder, name) in targets {
                let entry = gtk4::Button::with_label(&name);
                entry.add_css_class("menu-row");
                let ui = ui.clone();
                let popover = popover.clone();
                entry.connect_clicked(move |_| {
                    if ui.store.borrow_mut().move_to(id, folder) {
                        ui.save();
                    } else {
                        ui.status.set_text("That folder no longer exists");
                    }
                    popover.popdown();
                });
                column.append(&entry);
            }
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
    window.present();
}

impl Ui {
    /// Rebuilds the rows from the store.
    fn refresh(self: &Rc<Self>) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }

        let data = self.store.borrow();
        let mut groups: Vec<(Option<u64>, String)> = vec![(None, "Bookmarks bar".into())];
        for folder in &data.folders {
            groups.push((Some(folder.id), folder.name.clone()));
        }
        drop(data);

        for (folder_id, name) in groups {
            let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            header.add_css_class("list-group");
            let label = widgets::label(&name, "list-group-name");
            label.set_hexpand(true);
            label.set_xalign(0.0);
            header.append(&label);

            if let Some(id) = folder_id {
                let rename = gtk4::Button::with_label("Rename");
                rename.add_css_class("list-small");
                let delete = gtk4::Button::with_label("Delete folder");
                delete.add_css_class("list-small");
                header.append(&rename);
                header.append(&delete);

                {
                    let ui = self.clone();
                    let current = name.clone();
                    rename.connect_clicked(move |_| {
                        let ui = ui.clone();
                        let current = current.clone();
                        let window = ui.window.clone();
                        text_dialog(&window, "Rename folder", "Name", &current, move |text| {
                            ui.store.borrow_mut().rename_folder(id, &text);
                            ui.save();
                        });
                    });
                }
                {
                    let ui = self.clone();
                    delete.connect_clicked(move |_| {
                        ui.store.borrow_mut().remove_folder(id);
                        ui.save();
                    });
                }
            }

            let group_row = gtk4::ListBoxRow::new();
            group_row.set_activatable(false);
            group_row.set_selectable(false);
            group_row.set_child(Some(&header));
            self.list.append(&group_row);

            for bookmark in self.store.borrow().in_folder(folder_id) {
                let line = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
                line.add_css_class("list-row");
                let title = widgets::label(&bookmark.title, "list-title");
                title.set_xalign(0.0);
                title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                let url = widgets::label(&bookmark.url, "list-sub");
                url.set_xalign(0.0);
                url.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
                line.append(&title);
                line.append(&url);

                let row = gtk4::ListBoxRow::new();
                row.set_child(Some(&line));
                row.set_tooltip_text(Some(&bookmark.url));
                self.list.append(&row);
            }
        }
    }

    /// The id of the selected bookmark, if the selected row is a bookmark.
    fn selected(&self) -> Option<u64> {
        let index = self.list.selected_row()?.index();
        let data = self.store.borrow();
        let mut position = 0i32;
        let mut groups: Vec<Option<u64>> = vec![None];
        for folder in &data.folders {
            groups.push(Some(folder.id));
        }
        for folder in groups {
            position += 1;
            for bookmark in data.in_folder(folder) {
                if position == index {
                    return Some(bookmark.id);
                }
                position += 1;
            }
        }
        None
    }

    fn edit_selected(self: &Rc<Self>) {
        let Some(id) = self.selected() else {
            self.status.set_text("Select a bookmark first");
            return;
        };
        let Some(bookmark) = self.store.borrow().bookmark(id).cloned() else {
            return;
        };

        let mut targets: Vec<(Option<u64>, String)> = vec![(None, "Bookmarks bar".into())];
        for folder in &self.store.borrow().folders {
            targets.push((Some(folder.id), folder.name.clone()));
        }

        let ui = self.clone();
        edit_dialog(
            &self.window,
            &bookmark.title,
            &bookmark.url,
            &targets,
            bookmark.folder,
            move |title, url, folder| {
                let mut data = ui.store.borrow_mut();
                data.update(id, title, url);
                data.move_to(id, folder);
                drop(data);
                ui.save();
            },
        );
    }

    /// Writes the store, refreshes this window and the browser chrome.
    fn save(self: &Rc<Self>) {
        match self.store.borrow().save(&self.profile) {
            Ok(()) => self.status.set_text("Saved"),
            Err(error) => self
                .status
                .set_text(&format!("Could not save bookmarks: {error}")),
        }
        (self.actions.changed)();
        self.refresh();
    }
}

/// One text field and an OK button.
fn text_dialog(
    parent: &gtk4::Window,
    title: &str,
    field: &str,
    initial: &str,
    done: impl Fn(String) + 'static,
) {
    let window = gtk4::Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .default_width(380)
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
    body.append(&widgets::label(field, "settings-label"));
    let entry = gtk4::Entry::new();
    entry.set_text(initial);
    body.append(&entry);

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    let cancel = gtk4::Button::with_label("Cancel");
    let ok = gtk4::Button::with_label("OK");
    ok.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&ok);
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
        ok.connect_clicked(move |_| {
            done(entry.text().to_string());
            window.close();
        });
    }
    {
        let ok = ok.clone();
        entry.connect_activate(move |_| ok.emit_clicked());
    }
    window.present();
    entry.grab_focus();
    entry.select_region(0, -1);
}

/// Title, address and folder for one bookmark.
fn edit_dialog(
    parent: &gtk4::Window,
    title: &str,
    url: &str,
    folders: &[(Option<u64>, String)],
    folder: Option<u64>,
    done: impl Fn(&str, &str, Option<u64>) + 'static,
) {
    let window = gtk4::Window::builder()
        .title("Edit bookmark")
        .transient_for(parent)
        .modal(true)
        .default_width(460)
        .resizable(false)
        .build();
    window.add_css_class("list-dialog");
    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    window.set_titlebar(Some(&header));

    let body = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    body.set_margin_top(16);
    body.set_margin_bottom(16);
    body.set_margin_start(18);
    body.set_margin_end(18);

    body.append(&widgets::label("Title", "settings-label"));
    let title_entry = gtk4::Entry::new();
    title_entry.set_text(title);
    body.append(&title_entry);

    body.append(&widgets::label("Address", "settings-label"));
    let url_entry = gtk4::Entry::new();
    url_entry.set_text(url);
    body.append(&url_entry);

    body.append(&widgets::label("Folder", "settings-label"));
    let names: Vec<&str> = folders.iter().map(|(_, name)| name.as_str()).collect();
    let dropdown = gtk4::DropDown::from_strings(&names);
    let current = folders
        .iter()
        .position(|(id, _)| *id == folder)
        .unwrap_or(0);
    dropdown.set_selected(current as u32);
    body.append(&dropdown);

    let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    buttons.set_margin_top(8);
    let cancel = gtk4::Button::with_label("Cancel");
    let ok = gtk4::Button::with_label("Save");
    ok.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&ok);
    body.append(&buttons);
    window.set_child(Some(&body));

    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        let window = window.clone();
        let done = Rc::new(done);
        let folders = folders.to_vec();
        let title_entry = title_entry.clone();
        let url_entry = url_entry.clone();
        let dropdown = dropdown.clone();
        ok.connect_clicked(move |_| {
            let folder = folders
                .get(dropdown.selected() as usize)
                .map(|(id, _)| *id)
                .unwrap_or(None);
            done(
                &title_entry.text().to_string(),
                &url_entry.text().to_string(),
                folder,
            );
            window.close();
        });
    }
    window.present();
    title_entry.grab_focus();
    title_entry.select_region(0, -1);
}
