//! The main browser menu.
//!
//! Every entry either works or is disabled with a visible stage tag, so no row
//! is silent. The entries that need a later stage are disabled, not faked.

use std::cell::Cell;
use std::rc::Rc;

use gtk4::prelude::*;

use crate::brand;
use crate::chrome::widgets;
use crate::theme::{Theme, ThemeManager};

/// What the menu needs from the window.
pub struct MenuContext {
    pub window: gtk4::ApplicationWindow,
    pub theme: Rc<ThemeManager>,
    pub bookmarks_bar: gtk4::Revealer,
    pub status_bar: gtk4::Revealer,
    pub new_tab: Rc<dyn Fn()>,
    /// Stops the old host, waits for it, starts a new one.
    pub restart_engine: Rc<dyn Fn()>,
    /// Kills the host without a clean stop. Debug and lifecycle checks only;
    /// G6 removes or relabels it.
    pub crash_engine: Rc<dyn Fn()>,
    pub bookmarks: Rc<dyn Fn()>,
    pub history: Rc<dyn Fn()>,
    pub downloads: Rc<dyn Fn()>,
    /// The Extension Manager (G5).
    pub extensions: Rc<dyn Fn()>,
    /// G5.4: the Developer tools panel, docked under the page.
    pub devtools: Rc<dyn Fn()>,
    /// G5.3: view source of the active page.
    pub view_source: Rc<dyn Fn()>,
    pub settings: Rc<dyn Fn()>,
    /// Add or remove a bookmark for the active page.
    pub bookmark_page: Rc<dyn Fn()>,
    /// Download the page in the active tab.
    pub download_page: Rc<dyn Fn()>,
    /// The theme chosen in the menu, so the choice is saved.
    pub theme_changed: Rc<dyn Fn(crate::theme::Theme)>,
    /// Show or hide the bookmarks bar and the status bar.
    pub set_sidebar: Rc<dyn Fn(bool, bool)>,
    /// The mute state of the page on screen now.
    pub site_muted: bool,
    /// The browser-wide mute state.
    pub all_muted: bool,
    /// Mute or unmute the website of the page on screen.
    pub set_site_muted: Rc<dyn Fn(bool)>,
    /// Mute or unmute all sound in Foxium.
    pub set_all_muted: Rc<dyn Fn(bool)>,
}

/// The switches that show the sound state, so the toolbar and the menu stay
/// in step without a feedback loop.
pub struct MenuControls {
    site_mute: gtk4::Switch,
    all_mute: gtk4::Switch,
    site_guard: Rc<Cell<bool>>,
    all_guard: Rc<Cell<bool>>,
}

impl MenuControls {
    pub fn set_site_muted(&self, muted: bool) {
        if self.site_mute.is_active() == muted {
            return;
        }
        self.site_guard.set(true);
        self.site_mute.set_active(muted);
        self.site_guard.set(false);
    }

    pub fn set_all_muted(&self, muted: bool) {
        if self.all_mute.is_active() == muted {
            return;
        }
        self.all_guard.set(true);
        self.all_mute.set_active(muted);
        self.all_guard.set(false);
    }
}

struct RowSpec<'a> {
    label: &'a str,
    /// A shortcut for a working row, a stage tag for a disabled row.
    right: Option<&'a str>,
    reason: &'a str,
    action: Option<Rc<dyn Fn()>>,
}

impl<'a> RowSpec<'a> {
    fn disabled(label: &'a str, stage: &'a str, reason: &'a str) -> RowSpec<'a> {
        RowSpec {
            label,
            right: Some(stage),
            reason,
            action: None,
        }
    }
}

/// Builds the popover and its sound switches. The caller attaches the popover
/// to the menu button.
pub fn build(context: &MenuContext) -> (gtk4::Popover, MenuControls) {
    let popover = gtk4::Popover::new();
    popover.add_css_class("menu-panel");
    popover.set_has_arrow(false);
    popover.set_position(gtk4::PositionType::Bottom);
    // The menu button sits at the right edge, so the panel hangs from its right
    // side. Without this the panel runs past the window and is cut off.
    popover.set_halign(gtk4::Align::End);

    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
    content.set_size_request(300, -1);

    content.append(&row(
        &popover,
        RowSpec {
            label: "New tab",
            right: Some("Ctrl+T"),
            reason: "",
            action: Some(context.new_tab.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec::disabled("New window", "G9", "Multiple windows arrive in G9"),
    ));
    content.append(&separator());
    content.append(&row(
        &popover,
        RowSpec {
            label: "Bookmark this page",
            right: Some("Ctrl+D"),
            reason: "",
            action: Some(context.bookmark_page.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "Bookmarks",
            right: Some("manager"),
            reason: "",
            action: Some(context.bookmarks.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "History",
            right: Some("Ctrl+H"),
            reason: "",
            action: Some(context.history.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "Downloads",
            right: Some("Ctrl+J"),
            reason: "",
            action: Some(context.downloads.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "Download this page",
            right: None,
            reason: "",
            action: Some(context.download_page.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "Extensions",
            right: None,
            reason: "Install, enable and remove extensions",
            action: Some(context.extensions.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "Developer tools",
            right: Some("F12"),
            reason: "The console and the HTML of this page",
            action: Some(context.devtools.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "View source",
            right: Some("Ctrl+U"),
            reason: "The file of this page, fetched again",
            action: Some(context.view_source.clone()),
        },
    ));
    content.append(&separator());
    content.append(&zoom_row());
    let (site_row, site_mute, site_guard) = guarded_switch_row(
        "Mute this website",
        context.site_muted,
        context.set_site_muted.clone(),
    );
    content.append(&site_row);
    let (all_row, all_mute, all_guard) = guarded_switch_row(
        "Mute all sound",
        context.all_muted,
        context.set_all_muted.clone(),
    );
    content.append(&all_row);
    content.append(&separator());
    content.append(&row(
        &popover,
        RowSpec::disabled("Print", "M3", "Print is not available in M2"),
    ));
    content.append(&row(
        &popover,
        RowSpec::disabled("Find in page", "G8", "Find in page arrives in G8"),
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "Settings",
            right: Some("Ctrl+,"),
            reason: "",
            action: Some(context.settings.clone()),
        },
    ));
    content.append(&separator());

    content.append(&switch_row(
        "Bookmarks bar",
        context.bookmarks_bar.reveals_child(),
        {
            let bookmarks_bar = context.bookmarks_bar.clone();
            let status_bar = context.status_bar.clone();
            let persist = context.set_sidebar.clone();
            Rc::new(move |visible: bool| {
                bookmarks_bar.set_reveal_child(visible);
                persist(visible, status_bar.reveals_child());
            })
        },
    ));
    content.append(&switch_row(
        "Status bar",
        context.status_bar.reveals_child(),
        {
            let bookmarks_bar = context.bookmarks_bar.clone();
            let status_bar = context.status_bar.clone();
            let persist = context.set_sidebar.clone();
            Rc::new(move |visible: bool| {
                status_bar.set_reveal_child(visible);
                persist(bookmarks_bar.reveals_child(), visible);
            })
        },
    ));
    content.append(&theme_row(context));
    content.append(&separator());

    content.append(&row(
        &popover,
        RowSpec {
            label: "Restart engine",
            right: None,
            reason: "",
            action: Some(context.restart_engine.clone()),
        },
    ));
    content.append(&row(
        &popover,
        RowSpec {
            label: "Crash engine (test)",
            right: Some("debug"),
            reason: "",
            action: Some(context.crash_engine.clone()),
        },
    ));
    content.append(&separator());

    content.append(&row(
        &popover,
        RowSpec::disabled("Help", "release", "Help arrives with the first release"),
    ));
    content.append(&row(&popover, RowSpec {
        label: "About Foxium",
        right: None,
        reason: "",
        action: Some(Rc::new({
            let window = context.window.clone();
            move || about(&window)
        })),
    }));
    content.append(&row(&popover, RowSpec {
        label: "Quit Foxium",
        right: Some("Ctrl+Q"),
        reason: "",
        action: Some(Rc::new({
            let window = context.window.clone();
            move || window.close()
        })),
    }));

    // The menu is long. Cap its height so it still fits on a small screen;
    // the rows scroll inside the panel instead of pushing it off the bottom.
    let scrolled = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .propagate_natural_height(true)
        .max_content_height(700)
        .child(&content)
        .build();
    scrolled.add_css_class("menu-scroll");
    popover.set_child(Some(&scrolled));
    (
        popover,
        MenuControls {
            site_mute,
            all_mute,
            site_guard,
            all_guard,
        },
    )
}

fn row(popover: &gtk4::Popover, spec: RowSpec<'_>) -> gtk4::Button {
    let button = gtk4::Button::new();
    button.add_css_class("menu-row");

    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let label = widgets::label(spec.label, "menu-label");
    label.set_hexpand(true);
    label.set_xalign(0.0);
    line.append(&label);

    if let Some(right) = spec.right {
        let class = if spec.action.is_some() {
            "menu-shortcut"
        } else {
            "menu-tag"
        };
        line.append(&widgets::label(right, class));
    }
    button.set_child(Some(&line));

    match spec.action {
        Some(action) => {
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                popover.popdown();
                action();
            });
        }
        None => {
            button.set_sensitive(false);
            button.set_tooltip_text(Some(spec.reason));
        }
    }

    button
}

fn separator() -> gtk4::Separator {
    let separator = gtk4::Separator::new(gtk4::Orientation::Horizontal);
    separator.add_css_class("menu-sep");
    separator
}

fn zoom_row() -> gtk4::Box {
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    set_row_box(&line);

    let label = widgets::label("Zoom", "menu-label");
    label.set_hexpand(true);
    label.set_xalign(0.0);
    line.append(&label);

    let minus = gtk4::Button::with_label("−");
    minus.add_css_class("zoom-button");
    minus.set_sensitive(false);
    minus.set_tooltip_text(Some("Zoom arrives in G6"));

    let value = widgets::label("100%", "zoom-value");
    value.set_width_chars(5);
    value.set_xalign(0.5);

    let plus = gtk4::Button::with_label("+");
    plus.add_css_class("zoom-button");
    plus.set_sensitive(false);
    plus.set_tooltip_text(Some("Zoom arrives in G6"));

    line.append(&minus);
    line.append(&value);
    line.append(&plus);
    line
}

fn switch_row(text: &str, active: bool, on_toggle: Rc<dyn Fn(bool)>) -> gtk4::Box {
    guarded_switch_row(text, active, on_toggle).0
}

/// A switch row with a guard so a programmatic state update never looks like
/// a click by the user.
fn guarded_switch_row(
    text: &str,
    active: bool,
    on_toggle: Rc<dyn Fn(bool)>,
) -> (gtk4::Box, gtk4::Switch, Rc<Cell<bool>>) {
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    set_row_box(&line);

    let label = widgets::label(text, "menu-label");
    label.set_hexpand(true);
    label.set_xalign(0.0);
    line.append(&label);

    let guard = Rc::new(Cell::new(false));
    let switch = gtk4::Switch::new();
    switch.set_active(active);
    switch.set_valign(gtk4::Align::Center);
    let guard_for_click = guard.clone();
    switch.connect_active_notify(move |switch| {
        if guard_for_click.get() {
            return;
        }
        on_toggle(switch.is_active());
    });
    line.append(&switch);
    (line, switch, guard)
}

fn theme_row(context: &MenuContext) -> gtk4::Box {
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    set_row_box(&line);

    let label = widgets::label("Theme", "menu-label");
    label.set_hexpand(true);
    label.set_xalign(0.0);
    line.append(&label);

    let group = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    let mut buttons = Vec::new();

    for theme in Theme::ALL {
        let button = gtk4::ToggleButton::with_label(theme.label());
        if let Some(first) = buttons.first() {
            button.set_group(Some(first));
        }
        button.add_css_class("theme-choice");
        if theme == context.theme.mode() {
            button.set_active(true);
        }
        group.append(&button);
        buttons.push(button);
    }

    for (button, theme) in buttons.iter().zip(Theme::ALL) {
        let theme_manager = context.theme.clone();
        let window = context.window.clone();
        let persist = context.theme_changed.clone();
        button.connect_toggled(move |button| {
            if button.is_active() {
                theme_manager.apply(theme, &window);
                persist(theme);
            }
        });
    }

    line.append(&group);
    line
}

/// The padding used by rows that are not buttons.
fn set_row_box(line: &gtk4::Box) {
    line.set_margin_start(10);
    line.set_margin_end(8);
    line.set_margin_top(3);
    line.set_margin_bottom(3);
    line.set_valign(gtk4::Align::Center);
}

/// The About window: the transparent logo on the theme surface, in the app's
/// own palette. `gtk4::AboutDialog` is a stock GTK window with a grey face and
/// a selectable title that starts selected; this panel keeps the identity.
fn about(window: &gtk4::ApplicationWindow) {
    let dialog = gtk4::Window::builder()
        .transient_for(window)
        .modal(true)
        .title("About Foxium")
        .default_width(430)
        .resizable(false)
        .build();
    dialog.add_css_class("about-window");

    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    header.set_show_title_buttons(true);
    dialog.set_titlebar(Some(&header));

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    root.set_margin_top(20);
    root.set_margin_bottom(22);
    root.set_margin_start(28);
    root.set_margin_end(28);

    let logo = brand::logo(96);
    logo.set_halign(gtk4::Align::Center);

    let title = widgets::label("Foxium", "about-title");
    title.set_halign(gtk4::Align::Center);
    title.set_margin_top(6);

    let version = widgets::label(
        &format!("Version {}", env!("CARGO_PKG_VERSION")),
        "about-version",
    );
    version.set_halign(gtk4::Align::Center);

    let comment = widgets::label(
        "An independent browser for Linux, written in Rust with Servo and GTK 4.",
        "about-comment",
    );
    comment.set_halign(gtk4::Align::Center);
    comment.set_wrap(true);
    comment.set_justify(gtk4::Justification::Center);
    comment.set_margin_top(6);

    let license = widgets::label("Mozilla Public License 2.0", "about-license");
    license.set_halign(gtk4::Align::Center);

    let close = gtk4::Button::with_label("Close");
    close.add_css_class("about-close");
    close.set_halign(gtk4::Align::Center);
    close.set_margin_top(12);

    root.append(&logo);
    root.append(&title);
    root.append(&version);
    root.append(&comment);
    root.append(&license);
    root.append(&close);
    dialog.set_child(Some(&root));

    {
        let dialog = dialog.clone();
        close.connect_clicked(move |_| dialog.close());
    }

    // Escape closes, like any dialog.
    let keys = gtk4::EventControllerKey::new();
    let escape = dialog.clone();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk4::gdk::Key::Escape {
            escape.close();
            return gtk4::glib::Propagation::Stop;
        }
        gtk4::glib::Propagation::Proceed
    });
    dialog.add_controller(keys);

    // The application keeps the dialog alive while it is open.
    if let Some(application) = window.application() {
        dialog.set_application(Some(&application));
    }
    close.grab_focus();
    dialog.present();
}
