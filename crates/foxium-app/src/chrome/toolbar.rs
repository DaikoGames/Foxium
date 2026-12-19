//! The navigation toolbar: four navigation buttons, the omnibox, the actions.
//!
//! In G1 the buttons report their stage in the status bar and do not navigate.
//! The omnibox accepts text and reports what a later stage would do with it.

use gtk4::prelude::*;

use crate::chrome::extensions_bar::ExtensionsBar;
use crate::chrome::widgets;

pub struct Toolbar {
    pub root: gtk4::Box,
    pub entry: gtk4::Entry,
    pub back: gtk4::Button,
    pub forward: gtk4::Button,
    pub reload: gtk4::Button,
    pub home: gtk4::Button,
    pub star: gtk4::ToggleButton,
    /// Mutes or unmutes the current website inside Foxium.
    pub mute: gtk4::ToggleButton,
    pub security: gtk4::MenuButton,
    pub site_host: gtk4::Label,
    pub site_scheme: gtk4::Label,
    pub downloads: gtk4::Button,
    pub panel: gtk4::Button,
    pub menu: gtk4::MenuButton,
    /// G7.2: the action buttons of the enabled extensions.
    pub extensions: ExtensionsBar,
    omnibox: gtk4::Box,
}

impl Toolbar {
    pub fn new() -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        root.add_css_class("toolbar");

        let nav = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        nav.add_css_class("nav-group");
        nav.set_valign(gtk4::Align::Center);

        let back = widgets::icon_button("go-previous-symbolic", "Back (no page history yet)");
        let forward = widgets::icon_button("go-next-symbolic", "Forward (no page history yet)");
        let reload = widgets::icon_button("view-refresh-symbolic", "Reload (needs the engine)");
        let home = widgets::icon_button("go-home-symbolic", "Home");
        for (index, button) in [&back, &forward, &reload, &home].iter().enumerate() {
            if index > 0 {
                let separator = gtk4::Separator::new(gtk4::Orientation::Vertical);
                separator.add_css_class("nav-sep");
                nav.append(&separator);
            }
            nav.append(*button);
        }
        root.append(&nav);

        let omnibox = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        omnibox.add_css_class("omnibox");
        omnibox.set_hexpand(true);
        omnibox.set_valign(gtk4::Align::Center);

        let security = gtk4::MenuButton::builder()
            .icon_name("channel-secure-symbolic")
            .tooltip_text("Site information")
            .build();
        security.add_css_class("omnibox-security");
        security.add_css_class("secure");

        let entry = gtk4::Entry::builder()
            .placeholder_text("Search or enter address")
            .hexpand(true)
            .build();
        entry.add_css_class("omnibox-entry");

        let star = gtk4::ToggleButton::builder()
            .icon_name("non-starred-symbolic")
            .tooltip_text("Bookmark this page (Ctrl+D)")
            .build();
        star.add_css_class("omnibox-star");

        let mute = gtk4::ToggleButton::builder()
            .icon_name("audio-volume-high-symbolic")
            .tooltip_text("Mute this website")
            .build();
        mute.add_css_class("omnibox-star");

        omnibox.append(&security);
        omnibox.append(&entry);
        omnibox.append(&star);
        omnibox.append(&mute);
        root.append(&omnibox);

        // G7.2: the extension buttons sit between the address bar and the
        // browser actions, so they can never cover the address bar. More than
        // a few buttons go into the bar's own overflow menu.
        let extensions = ExtensionsBar::new();
        root.append(&extensions.root);

        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        actions.add_css_class("actions");
        actions.set_valign(gtk4::Align::Center);

        let downloads = widgets::icon_button("folder-download-symbolic", "Downloads (Ctrl+J)");
        let panel = widgets::icon_button("view-list-symbolic", "History (Ctrl+H)");

        // The accent square with three lines: the fox itself is the header
        // brand, so the menu button stays a quiet control.
        let menu_icon = gtk4::Image::from_icon_name("open-menu-symbolic");
        menu_icon.set_pixel_size(16);
        let menu = gtk4::MenuButton::builder()
            .tooltip_text("Main menu")
            .child(&menu_icon)
            .build();
        menu.add_css_class("menu-button");

        actions.append(&downloads);
        actions.append(&panel);
        actions.append(&menu);
        root.append(&actions);

        // Site panel for the security indicator.
        let site_host = widgets::label("servo.org", "site-title");
        let site_scheme = widgets::label("Secure connection", "site-sub");
        let site_note = widgets::label("Address of this page", "site-note");
        let site_box = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
        site_box.set_size_request(230, -1);
        site_box.append(&site_host);
        site_box.append(&site_scheme);
        site_box.append(&site_note);
        let site_popover = gtk4::Popover::new();
        site_popover.add_css_class("site-panel");
        site_popover.set_has_arrow(false);
        site_popover.set_child(Some(&site_box));
        security.set_popover(Some(&site_popover));

        Self {
            root,
            entry,
            back,
            forward,
            reload,
            home,
            star,
            mute,
            security,
            site_host,
            site_scheme,
            downloads,
            panel,
            menu,
            extensions,
            omnibox,
        }
    }

    /// Shows the lock for https, an open lock for http, a magnifier otherwise.
    pub fn set_security_from_url(&self, url: &str) {
        match url::Url::parse(url) {
            Ok(parsed) if parsed.scheme() == "https" => self.set_security(true),
            Ok(parsed) if parsed.scheme() == "http" => self.set_security(false),
            _ => self.set_security(false),
        }
    }

    fn set_security(&self, secure: bool) {
        let icon = if secure {
            "channel-secure-symbolic"
        } else {
            "channel-insecure-symbolic"
        };
        self.security.set_icon_name(icon);
        if secure {
            self.security.add_css_class("secure");
        } else {
            self.security.remove_css_class("secure");
        }
    }

    /// Updates the site panel text from the active tab URL.
    pub fn set_site(&self, url: &str) {
        let (host, scheme) = match url::Url::parse(url) {
            Ok(parsed) => (
                parsed.host_str().unwrap_or("").to_string(),
                parsed.scheme().to_string(),
            ),
            Err(_) => (String::new(), String::new()),
        };

        if host.is_empty() {
            self.site_host.set_text("No page");
            self.site_scheme
                .set_text("Open a page, or use the address bar");
        } else {
            self.site_host.set_text(&host);
            self.site_scheme.set_text(&match scheme.as_str() {
                "https" => "Secure connection".to_string(),
                "http" => "Not secure".to_string(),
                other => format!("Scheme {other}"),
            });
        }
    }

    /// Marks the omnibox with the focus ring.
    pub fn set_focused(&self, focused: bool) {
        if focused {
            self.omnibox.add_css_class("focused");
        } else {
            self.omnibox.remove_css_class("focused");
        }
    }
}
