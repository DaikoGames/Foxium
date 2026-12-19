//! G7.2: the extension toolbar.
//!
//! One button per enabled extension that declares an action. The bar sits
//! between the address bar and the browser actions, so it can never cover the
//! address bar. Above [`MAX_INLINE`] buttons the rest move into an overflow
//! menu; the address bar keeps its space at every count.
//!
//! An update only touches this bar. A badge change rewrites two labels of one
//! button, and never rebuilds the header or the tab strip. A structural change
//! (an extension installed, removed, enabled, disabled or reloaded) rebuilds
//! the buttons of this bar alone.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gtk4::prelude::*;

use crate::extension_host::ActionButton;

/// How many buttons stay in the toolbar before the overflow menu takes over.
pub const MAX_INLINE: usize = 4;

struct Entry {
    extension_id: String,
    button: gtk4::Button,
    badge: gtk4::Label,
    image: gtk4::Image,
    icon: Option<PathBuf>,
}

/// The extension area of the toolbar.
pub struct ExtensionsBar {
    pub root: gtk4::Box,
    inline: gtk4::Box,
    overflow: gtk4::MenuButton,
    overflow_list: gtk4::Box,
    entries: RefCell<Vec<Entry>>,
    /// The identity of the visible buttons, so a badge update can skip a
    /// rebuild.
    structure: RefCell<String>,
    provider: gtk4::CssProvider,
}

impl ExtensionsBar {
    pub fn new() -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        root.add_css_class("ext-actions");
        root.set_valign(gtk4::Align::Center);

        let inline = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
        inline.add_css_class("ext-inline");
        root.append(&inline);

        let overflow = gtk4::MenuButton::new();
        overflow.set_icon_name("view-more-symbolic");
        overflow.set_tooltip_text(Some("More extensions"));
        overflow.add_css_class("icon-button");
        overflow.add_css_class("ext-overflow");
        overflow.set_visible(false);
        let popover = gtk4::Popover::new();
        popover.set_has_arrow(false);
        popover.add_css_class("ext-overflow-popover");
        let overflow_list = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        overflow_list.add_css_class("ext-overflow-list");
        popover.set_child(Some(&overflow_list));
        overflow.set_popover(Some(&popover));
        root.append(&overflow);

        // One provider for every badge colour of this bar. It is replaced on
        // each rebuild, so a colour an extension set once does not stay in the
        // display for ever.
        let provider = gtk4::CssProvider::new();
        if let Some(display) = gtk4::gdk::Display::default() {
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }

        Self {
            root,
            inline,
            overflow,
            overflow_list,
            entries: RefCell::new(Vec::new()),
            structure: RefCell::new(String::new()),
            provider,
        }
    }

    /// Shows the buttons for `tab`. `on_click` runs with the extension id of
    /// the pressed button.
    pub fn update(
        &self,
        buttons: &[ActionButton],
        tab: u64,
        on_click: Rc<dyn Fn(String)>,
    ) {
        let visible: Vec<&ActionButton> = buttons
            .iter()
            .filter(|button| {
                // A page action is hidden until the extension shows it in this
                // tab, as in Chrome. A global action is always there.
                !button.state.page_action || button.state.page_action_tabs.contains(&tab)
            })
            .collect();
        let structure: String = visible
            .iter()
            .map(|button| {
                format!(
                    "{}|{}|{}",
                    button.extension_id,
                    button
                        .icon
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default(),
                    button.state.page_action
                )
            })
            .collect::<Vec<_>>()
            .join(";");
        if structure == *self.structure.borrow() {
            // The same buttons: only their state can have changed.
            for entry in self.entries.borrow().iter() {
                if let Some(button) = visible
                    .iter()
                    .find(|button| button.extension_id == entry.extension_id)
                {
                    apply_state(entry, button, tab);
                }
            }
            return;
        }
        *self.structure.borrow_mut() = structure;

        while let Some(child) = self.inline.first_child() {
            self.inline.remove(&child);
        }
        while let Some(child) = self.overflow_list.first_child() {
            self.overflow_list.remove(&child);
        }
        let mut entries = Vec::new();
        let mut css = String::new();
        let mut colors: Vec<(String, String)> = Vec::new();
        for (index, button) in visible.iter().enumerate() {
            let entry = make_entry(button, &on_click);
            let color = safe_color(&button.state.badge_color);
            let class = match colors.iter().find(|(known, _)| known == &color) {
                Some((_, class)) => class.clone(),
                None => {
                    let class = format!("foxium-badge-{}", colors.len());
                    css.push_str(&format!(".{class} {{ background-color: {color}; }}\n"));
                    colors.push((color, class.clone()));
                    class
                }
            };
            entry.badge.add_css_class(&class);
            apply_state(&entry, button, tab);
            // The first buttons stay inline; the rest are one press away.
            if index < MAX_INLINE {
                self.inline.append(&entry.button);
            } else {
                let row = gtk4::Button::new();
                row.add_css_class("ext-overflow-row");
                let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
                let icon = gtk4::Image::from_icon_name("application-x-addon-symbolic");
                icon.set_pixel_size(16);
                content.append(&icon);
                let label = gtk4::Label::new(Some(&button_label(button)));
                label.set_xalign(0.0);
                label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                content.append(&label);
                row.set_child(Some(&content));
                let id = button.extension_id.clone();
                let callback = on_click.clone();
                row.connect_clicked(move |_| callback(id.clone()));
                self.overflow_list.append(&row);
                self.overflow_list.append(&entry.button);
            }
            entries.push(entry);
        }
        self.overflow
            .set_visible(visible.len() > MAX_INLINE);
        let _ = self.provider.load_from_data(&css);
        *self.entries.borrow_mut() = entries;
    }
}

impl Default for ExtensionsBar {
    fn default() -> Self {
        Self::new()
    }
}

/// The text of the overflow row.
fn button_label(button: &ActionButton) -> String {
    if button.state.title.is_empty() {
        button.name.clone()
    } else {
        button.state.title.clone()
    }
}

/// One button with its image and badge.
fn make_entry(button: &ActionButton, on_click: &Rc<dyn Fn(String)>) -> Entry {
    let image = match &button.icon {
        Some(path) => gtk4::Image::from_file(path),
        None => gtk4::Image::from_icon_name("application-x-addon-symbolic"),
    };
    image.set_pixel_size(16);

    let badge = gtk4::Label::new(None);
    badge.add_css_class("ext-badge");
    badge.set_halign(gtk4::Align::End);
    badge.set_valign(gtk4::Align::Start);
    badge.set_visible(false);

    let overlay = gtk4::Overlay::new();
    overlay.set_child(Some(&image));
    overlay.add_overlay(&badge);

    let control = gtk4::Button::new();
    control.set_child(Some(&overlay));
    control.add_css_class("icon-button");
    control.add_css_class("ext-action");
    let id = button.extension_id.clone();
    let callback = on_click.clone();
    control.connect_clicked(move |_| callback(id.clone()));

    Entry {
        extension_id: button.extension_id.clone(),
        button: control,
        badge,
        image,
        icon: button.icon.clone(),
    }
}

/// Writes the badge, the tooltip and the enabled state of one button.
fn apply_state(entry: &Entry, button: &ActionButton, tab: u64) {
    let badge = &button.state.badge;
    entry.badge.set_text(badge);
    entry.badge.set_visible(!badge.is_empty());
    let title = if button.state.title.is_empty() {
        button.name.clone()
    } else {
        button.state.title.clone()
    };
    entry.button.set_tooltip_text(Some(&title));
    let enabled = !button.state.disabled_all && !button.state.disabled_tabs.contains(&tab);
    entry.button.set_sensitive(enabled);
    if entry.icon.is_none() {
        entry.image.set_icon_name(Some("application-x-addon-symbolic"));
    }
}

/// A colour that is safe to put in a CSS rule. Anything else falls back to the
/// Chrome default red: a badge colour is text from an extension and never a
/// way to write CSS.
fn safe_color(text: &str) -> String {
    const NAMES: [&str; 12] = [
        "red", "green", "blue", "orange", "purple", "gray", "grey", "black", "white", "yellow",
        "teal", "maroon",
    ];
    let text = text.trim();
    if let Some(hex) = text.strip_prefix('#')
        && !hex.is_empty()
        && hex.len() <= 8
        && hex.chars().all(|character| character.is_ascii_hexdigit())
    {
        return text.to_string();
    }
    let lower = text.to_ascii_lowercase();
    if NAMES.contains(&lower.as_str()) {
        return lower;
    }
    "#c0392b".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colour_that_is_not_a_colour_falls_back_to_red() {
        assert_eq!(safe_color("#0f0"), "#0f0");
        assert_eq!(safe_color("orange"), "orange");
        assert_eq!(safe_color("#ff0000; } body { display: none"), "#c0392b");
        assert_eq!(safe_color("url(x)"), "#c0392b");
        assert_eq!(safe_color(""), "#c0392b");
    }
}
