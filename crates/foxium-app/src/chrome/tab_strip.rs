//! The tab strip: one entry per tab, a new-tab button and a tab list.
//!
//! Tabs are real widgets with real select/close behaviour. They show no page:
//! the title and the favicon come from the sample model until G3/G4.

use std::rc::Rc;

use gtk4::prelude::*;

use crate::chrome::widgets;
use crate::model::{Tab, TabModel};

/// Tab width limits from `M2_UI_DESIGN.md` §2.
const TAB_WIDTH: i32 = 208;

pub struct TabStrip {
    pub root: gtk4::Box,
    pub add: gtk4::Button,
    pub overflow: gtk4::MenuButton,
    tabs: gtk4::Box,
    list: gtk4::Box,
}

impl TabStrip {
    pub fn new() -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        root.add_css_class("tab-strip");
        root.set_hexpand(true);
        root.set_halign(gtk4::Align::Fill);

        // The strip clips tabs that do not fit. The tab list button shows all of
        // them. Shrinking to the 96 px minimum is stage G4.
        let tabs = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        tabs.add_css_class("tabs");
        tabs.set_hexpand(true);
        tabs.set_halign(gtk4::Align::Start);
        tabs.set_overflow(gtk4::Overflow::Hidden);
        root.append(&tabs);

        let add = widgets::icon_button_sized("list-add-symbolic", "New tab (Ctrl+T)", 16);
        // Drop the shared icon-button rule, so the new-tab size is exact.
        add.remove_css_class("icon-button");
        add.add_css_class("new-tab");
        root.append(&add);

        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
        let popover = gtk4::Popover::new();
        popover.add_css_class("menu-panel");
        popover.set_has_arrow(false);
        popover.set_position(gtk4::PositionType::Bottom);
        popover.set_child(Some(&list));

        let overflow = gtk4::MenuButton::builder()
            .icon_name("pan-down-symbolic")
            .tooltip_text("All tabs")
            .build();
        overflow.add_css_class("icon-button");
        overflow.set_popover(Some(&popover));

        Self {
            root,
            add,
            overflow,
            tabs,
            list,
        }
    }

    /// Rebuilds every tab entry from `model`.
    pub fn rebuild(&self, model: &TabModel, select: &Rc<dyn Fn(u32)>, close: &Rc<dyn Fn(u32)>) {
        while let Some(child) = self.tabs.first_child() {
            self.tabs.remove(&child);
        }
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }

        let active = model.active().id;
        for tab in model.tabs() {
            self.tabs
                .append(&build_tab(tab, tab.id == active, select, close));
            self.list
                .append(&build_list_row(tab, tab.id == active, select, &self.overflow));
        }
    }
}

fn build_tab(
    tab: &Tab,
    active: bool,
    select: &Rc<dyn Fn(u32)>,
    close: &Rc<dyn Fn(u32)>,
) -> gtk4::Box {
    let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    root.add_css_class("tab");
    if active {
        root.add_css_class("active");
    }
    root.set_size_request(TAB_WIDTH, -1);
    root.set_halign(gtk4::Align::Start);
    root.set_valign(gtk4::Align::Center);
    root.set_tooltip_text(Some(if tab.url.is_empty() {
        "New tab"
    } else {
        tab.url.as_str()
    }));

    root.append(&widgets::color_square(widgets::rgb(tab.color), 16));

    let title = widgets::label(&tab.title, "tab-title");
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    title.set_max_width_chars(24);
    title.set_hexpand(true);
    title.set_xalign(0.0);
    root.append(&title);

    let close_button = widgets::icon_button_sized("window-close-symbolic", "Close tab", 12);
    close_button.add_css_class("tab-close");
    close_button.set_visible(active);
    root.append(&close_button);

    let click = gtk4::GestureClick::new();
    let select = select.clone();
    let id = tab.id;
    click.connect_pressed(move |gesture, _, _, _| {
        gesture.set_state(gtk4::EventSequenceState::Claimed);
        select(id);
    });
    root.add_controller(click);

    let close_handler = close.clone();
    let id = tab.id;
    close_button.connect_clicked(move |_| close_handler(id));

    // The close button shows on the active tab and on hover.
    let motion = gtk4::EventControllerMotion::new();
    let close_on_enter = close_button.clone();
    motion.connect_enter(move |_, _, _| close_on_enter.set_visible(true));
    let close_on_leave = close_button.clone();
    motion.connect_leave(move |_| close_on_leave.set_visible(active));
    root.add_controller(motion);

    root
}

fn build_list_row(
    tab: &Tab,
    active: bool,
    select: &Rc<dyn Fn(u32)>,
    overflow: &gtk4::MenuButton,
) -> gtk4::Button {
    let row = gtk4::Button::new();
    row.add_css_class("menu-row");
    if active {
        row.add_css_class("active");
    }

    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    line.append(&widgets::color_square(widgets::rgb(tab.color), 12));
    let label = widgets::label(&tab.title, "menu-label");
    label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    label.set_max_width_chars(30);
    label.set_xalign(0.0);
    line.append(&label);
    row.set_child(Some(&line));

    let select = select.clone();
    let overflow = overflow.clone();
    let id = tab.id;
    row.connect_clicked(move |_| {
        select(id);
        overflow.popdown();
    });

    row
}
