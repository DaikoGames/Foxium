//! The bookmarks toolbar.
//!
//! Built from the bookmark store on every change: root bookmarks are buttons,
//! folders are menus, and the last button opens the manager. Nothing here is
//! sample data any more.

use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;

use crate::chrome::widgets;
use crate::model::Rgb;
use crate::store::bookmarks::Bookmarks;

/// The palette the favicon squares cycle through.
const PALETTE: [Rgb; 3] = [
    Rgb(0xFF, 0x7A, 0x41),
    Rgb(0x66, 0xA0, 0xEB),
    Rgb(0xF4, 0xA8, 0x2F),
];

pub struct BookmarksBar {
    pub root: gtk4::Box,
    /// Where the entries go; rebuilt in place.
    inner: gtk4::Box,
    more: gtk4::Button,
    /// The manager action, set once by the first rebuild. The button connects
    /// to it a single time, so a rebuild never stacks handlers.
    manage: Rc<RefCell<Option<Rc<dyn Fn()>>>>,
}

impl BookmarksBar {
    pub fn new() -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        root.add_css_class("bookmarks-bar");
        root.set_valign(gtk4::Align::Center);

        let inner = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        root.append(&inner);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        root.append(&spacer);

        let more = widgets::icon_button_sized("pan-end-symbolic", "Manage bookmarks", 14);
        more.add_css_class("bookmark-more");
        root.append(&more);

        let manage: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        {
            let manage = manage.clone();
            more.connect_clicked(move |_| {
                let action = manage.borrow().clone();
                if let Some(action) = action {
                    action();
                }
            });
        }

        Self {
            root,
            inner,
            more,
            manage,
        }
    }

    /// Rebuilds the bar from the store.
    pub fn rebuild(
        &self,
        data: &Bookmarks,
        open: &Rc<dyn Fn(String)>,
        manage: &Rc<dyn Fn()>,
    ) {
        while let Some(child) = self.inner.first_child() {
            self.inner.remove(&child);
        }
        self.more.set_tooltip_text(Some("Bookmark manager"));

        let root_items = data.in_folder(None);
        if root_items.is_empty() && data.folders.is_empty() {
            let hint = widgets::label("No bookmarks yet — Ctrl+D saves this page", "bookmark-empty");
            self.inner.append(&hint);
        }

        for (index, bookmark) in root_items.iter().enumerate() {
            let button = gtk4::Button::new();
            button.add_css_class("bookmark");
            button.set_tooltip_text(Some(&bookmark.url));
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 5);
            line.append(&widgets::color_square(
                widgets::rgb(PALETTE[index % PALETTE.len()]),
                12,
            ));
            let title = widgets::label(&bookmark.title, "");
            title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            title.set_max_width_chars(18);
            line.append(&title);
            button.set_child(Some(&line));

            let open = open.clone();
            let url = bookmark.url.clone();
            button.connect_clicked(move |_| open(url.clone()));
            self.inner.append(&button);
        }

        for folder in &data.folders {
            let items = data.in_folder(Some(folder.id));
            let button = gtk4::MenuButton::new();
            button.add_css_class("bookmark");
            let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 5);
            let icon = gtk4::Image::from_icon_name("folder-symbolic");
            icon.set_pixel_size(14);
            line.append(&icon);
            line.append(&widgets::label(&folder.name, ""));
            let chevron = gtk4::Image::from_icon_name("pan-end-symbolic");
            chevron.set_pixel_size(10);
            line.append(&chevron);
            button.set_child(Some(&line));

            let popover = gtk4::Popover::new();
            let column = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
            column.set_size_request(260, -1);
            if items.is_empty() {
                column.append(&widgets::label("This folder is empty", "menu-label"));
            }
            for bookmark in items {
                let entry = gtk4::Button::new();
                entry.add_css_class("menu-row");
                let text = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
                let title = widgets::label(&bookmark.title, "menu-label");
                title.set_xalign(0.0);
                let url = widgets::label(&bookmark.url, "list-sub");
                url.set_xalign(0.0);
                url.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
                text.append(&title);
                text.append(&url);
                entry.set_child(Some(&text));

                let open = open.clone();
                let target = bookmark.url.clone();
                let popover = popover.clone();
                entry.connect_clicked(move |_| {
                    open(target.clone());
                    popover.popdown();
                });
                column.append(&entry);
            }
            popover.set_child(Some(&column));
            button.set_popover(Some(&popover));
            self.inner.append(&button);
        }

        // The manager is always one click away, even with an empty bar.
        *self.manage.borrow_mut() = Some(manage.clone());
    }
}
