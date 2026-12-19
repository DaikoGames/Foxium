//! The status bar.
//!
//! The owner approved it as debug-only. It is shown in G1 because it is where
//! every placeholder says which stage it belongs to. In G2 it also carries the
//! engine-host state chip, so the lifecycle is visible without a console.

use gtk4::prelude::*;

use crate::chrome::widgets;

pub struct StatusBar {
    pub root: gtk4::Box,
    text: gtk4::Label,
    link: gtk4::Label,
    engine: gtk4::Label,
}

impl StatusBar {
    pub fn new() -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        root.add_css_class("status-bar");
        root.set_valign(gtk4::Align::Center);

        let text = widgets::label("Ready", "status-text");
        text.set_hexpand(true);
        text.set_xalign(0.0);
        text.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        root.append(&text);

        let link = widgets::label("", "status-link");
        link.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        link.set_max_width_chars(48);
        root.append(&link);

        let engine = widgets::label("engine: stopped", "engine-chip");
        engine.set_tooltip_text(Some("State of the engine host process"));
        root.append(&engine);

        Self {
            root,
            text,
            link,
            engine,
        }
    }

    /// Replaces the left message.
    pub fn set_message(&self, message: &str) {
        self.text.set_text(message);
    }

    /// Replaces the right chip: the active tab URL, or nothing.
    pub fn set_link(&self, link: &str) {
        self.link.set_text(link);
        self.link.set_visible(!link.is_empty());
    }

    /// Shows the engine host state. `healthy` colours the chip as good.
    pub fn set_engine(&self, state: &str, healthy: bool) {
        self.engine.set_text(&format!("engine: {state}"));
        self.engine.remove_css_class("ok");
        self.engine.remove_css_class("bad");
        self.engine.add_css_class(if healthy { "ok" } else { "bad" });
    }
}
