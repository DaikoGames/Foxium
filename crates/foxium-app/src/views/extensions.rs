//! G5.1: the Extension Manager.
//!
//! One window that lists what is installed and does what it says: install from
//! a folder, a ZIP, a CRX or an XPI, install from a Chrome Web Store or Firefox
//! Add-ons link, load an unpacked development extension, check for updates,
//! update, enable, disable, reload, remove, show details and permissions, open
//! the folder, show errors.
//!
//! Every row is built from the registry at the moment the window is drawn, so
//! the state on screen is the state on disk. An extension is "enabled" only when
//! the registry says so; a script already running in an old page is reported as
//! such, because a page keeps a script it has until it reloads.
//!
//! Network work (a store download, an update check) runs on a worker thread and
//! comes back to the GTK thread through an `async_channel`, so a slow store never
//! freezes the window. The package is verified again inside the installer; the
//! manager never installs bytes it downloaded itself without that check.

use std::path::Path;
use std::rc::Rc;

use gtk4::prelude::*;

use crate::chrome::widgets;
use crate::extension_host::Extensions;
use crate::extensions::install::MAX_PACKAGE_BYTES;
use crate::extensions::store::{self, Store};
use crate::extensions::{InstalledExtension, manifest, permissions, update};

/// What the window needs from the browser.
pub struct Actions {
    /// Something changed that open pages must see: re-inject content scripts.
    pub changed: Rc<dyn Fn()>,
    /// The number of open page tabs, for the reload hint.
    pub open_tabs: Rc<dyn Fn() -> usize>,
    /// G7: opens the popup (`true`) or the options page of one extension in a
    /// real web document. Answers the reason when it cannot.
    pub open_document: Rc<dyn Fn(String, bool) -> Result<(), String>>,
}

struct Ui {
    parent: gtk4::Window,
    extensions: Rc<Extensions>,
    actions: Actions,
    list: gtk4::ListBox,
    status: gtk4::Label,
    developer: gtk4::Switch,
    warning: gtk4::Label,
    path: gtk4::Entry,
    store_link: gtk4::Entry,
    store_button: gtk4::Button,
    updates: gtk4::Button,
}

pub fn open(parent: &gtk4::ApplicationWindow, extensions: Rc<Extensions>, actions: Actions) {
    let window = gtk4::Window::builder()
        .title("Extensions")
        .transient_for(parent)
        .default_width(980)
        .default_height(700)
        .build();
    window.add_css_class("list-window");

    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    window.set_titlebar(Some(&header));

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);

    let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    bar.add_css_class("list-toolbar");
    let folder = gtk4::Button::with_label("Install from folder…");
    let archive = gtk4::Button::with_label("Install ZIP, CRX or XPI…");
    let unpacked = gtk4::Button::with_label("Load unpacked…");
    let updates = gtk4::Button::with_label("Check for updates");
    let developer = gtk4::Switch::new();
    developer.set_active(true);
    developer.set_valign(gtk4::Align::Center);
    let developer_label = widgets::label("Developer Mode", "list-sub");
    bar.append(&folder);
    bar.append(&archive);
    bar.append(&unpacked);
    bar.append(&updates);
    bar.append(&developer);
    bar.append(&developer_label);
    root.append(&bar);

    // A typed path works without a desktop file chooser, which is the only
    // way to install on a machine that has none. The chooser buttons stay for
    // the common case.
    let path_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    path_row.add_css_class("list-toolbar");
    let path = gtk4::Entry::new();
    path.set_placeholder_text(Some("Path to an extension folder, a .zip, .crx or .xpi file"));
    path.set_hexpand(true);
    let install_path = gtk4::Button::with_label("Install this path");
    let unpacked_path = gtk4::Button::with_label("Load unpacked path");
    path_row.append(&path);
    path_row.append(&install_path);
    path_row.append(&unpacked_path);
    root.append(&path_row);

    // The stores cannot install into Foxium from their own pages: the Chrome
    // button talks to a private Chrome API and the Firefox button uses
    // `InstallTrigger`. A store link is the route that works, and the package
    // still comes from the store's own official address.
    let store_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    store_row.add_css_class("list-toolbar");
    let store_link = gtk4::Entry::new();
    store_link.set_placeholder_text(Some("Paste a Chrome Web Store or Firefox Add-ons link"));
    store_link.set_hexpand(true);
    let store_button = gtk4::Button::with_label("Install from store");
    store_row.append(&store_link);
    store_row.append(&store_button);
    root.append(&store_row);

    let warning = widgets::label(
        "Unsigned local extensions are not independently verified. Developer Mode lets them run; remove any extension you do not trust.",
        "list-sub",
    );
    warning.set_xalign(0.0);
    warning.set_margin_start(10);
    warning.set_margin_end(10);
    warning.set_margin_top(4);
    warning.set_margin_bottom(4);
    warning.set_wrap(true);
    root.append(&warning);

    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::None);
    list.add_css_class("list-rows");
    let scroll = gtk4::ScrolledWindow::new();
    scroll.set_child(Some(&list));
    scroll.set_vexpand(true);
    root.append(&scroll);

    let status = widgets::label("", "list-status");
    status.set_xalign(0.0);
    status.set_margin_start(10);
    status.set_margin_end(10);
    status.set_margin_bottom(6);
    status.set_wrap(true);
    root.append(&status);
    window.set_child(Some(&root));

    let ui = Rc::new(Ui {
        parent: window.clone(),
        extensions,
        actions,
        list: list.clone(),
        status: status.clone(),
        developer: developer.clone(),
        warning: warning.clone(),
        path: path.clone(),
        store_link: store_link.clone(),
        store_button: store_button.clone(),
        updates: updates.clone(),
    });
    ui.refresh();

    {
        let ui = ui.clone();
        install_path.connect_clicked(move |_| ui.install_path());
    }
    {
        let ui = ui.clone();
        unpacked_path.connect_clicked(move |_| {
            let text = ui.path.text().to_string();
            if text.trim().is_empty() {
                ui.status.set_text("Type the path of the development folder first");
                return;
            }
            ui.install(Path::new(text.trim()), Kind::Unpacked);
        });
    }
    {
        let ui = ui.clone();
        path.connect_activate(move |_| ui.install_path());
    }
    {
        let ui = ui.clone();
        store_button.connect_clicked(move |_| ui.install_store());
    }
    {
        let ui = ui.clone();
        store_link.connect_activate(move |_| ui.install_store());
    }
    {
        let ui = ui.clone();
        updates.connect_clicked(move |_| ui.check_updates());
    }
    {
        let ui = ui.clone();
        developer.connect_state_set(move |_, on| {
            ui.warning.set_visible(on);
            if !on {
                ui.status.set_text(
                    "Developer Mode is off: an unsigned local extension cannot be installed until it is on. A store package still installs, because its signature is checked.",
                );
            }
            gtk4::glib::Propagation::Proceed
        });
    }
    {
        let ui = ui.clone();
        folder.connect_clicked(move |_| {
            let ui = ui.clone();
            let chooser = ui.clone();
            choose(
                &ui.parent,
                gtk4::FileChooserAction::SelectFolder,
                "Choose an extension folder",
                move |path| chooser.install(&path, Kind::Folder),
            );
        });
    }
    {
        let ui = ui.clone();
        archive.connect_clicked(move |_| {
            let ui = ui.clone();
            let chooser = ui.clone();
            choose(
                &ui.parent,
                gtk4::FileChooserAction::Open,
                "Choose an extension package",
                move |path| chooser.install(&path, Kind::detect(&path)),
            );
        });
    }
    {
        let ui = ui.clone();
        unpacked.connect_clicked(move |_| {
            let ui = ui.clone();
            let chooser = ui.clone();
            choose(
                &ui.parent,
                gtk4::FileChooserAction::SelectFolder,
                "Choose the development folder",
                move |path| chooser.install(&path, Kind::Unpacked),
            );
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

/// What kind of thing the user asked to install.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Folder,
    Zip,
    /// A `.crx` or `.xpi` package: its signature is checked, so Developer Mode
    /// is not what decides whether it installs.
    Package,
    Unpacked,
}

impl Kind {
    /// Decides by what the path looks like. A folder is a folder; a file is
    /// decided by its name, and the installer checks the contents anyway.
    fn detect(path: &Path) -> Self {
        if path.is_dir() {
            return Self::Folder;
        }
        match path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("zip") => Self::Zip,
            Some("crx") | Some("xpi") => Self::Package,
            _ => Self::Folder,
        }
    }
}

impl Ui {
    fn refresh(self: &Rc<Self>) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        let entries = self.extensions.all();
        if entries.is_empty() {
            let empty = widgets::label(
                "No extensions installed. Paste a store link, install a folder, ZIP, CRX or XPI, or load an unpacked extension in Developer Mode.",
                "list-sub",
            );
            empty.set_xalign(0.0);
            empty.set_margin_top(12);
            empty.set_margin_start(10);
            self.list.append(&empty);
            self.status.set_text(if self.extensions.persists() {
                "Extensions live in the Foxium profile and stay installed after a restart."
            } else {
                "Temporary mode: nothing is saved, so no extension is listed at the next start."
            });
            return;
        }

        for entry in entries {
            let row_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            row_box.add_css_class("list-row");
            row_box.set_margin_top(4);
            row_box.set_margin_bottom(4);

            if let Some(icon) = self.icon_for(&entry) {
                row_box.append(&icon);
            }

            let text = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
            text.set_hexpand(true);

            let title_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
            let title = widgets::label(&format!("{} {}", entry.name, entry.version), "list-title");
            title.set_xalign(0.0);
            title_row.append(&title);
            let badge = self.extensions.action_state(&entry.id).badge;
            if !badge.is_empty() {
                let badge_label = widgets::label(&badge, "list-sub");
                badge_label.set_tooltip_text(Some("Badge text the extension set with chrome.action"));
                title_row.append(&badge_label);
            }
            text.append(&title_row);

            if let Some(info) = &entry.update {
                let mut line = format!("Update {} available", info.version);
                if !info.permissions_added.is_empty() {
                    line.push_str(&format!(
                        " — asks for new permissions: {}",
                        info.permissions_added.join(", ")
                    ));
                }
                let update_label = widgets::label(&line, "list-sub");
                update_label.set_xalign(0.0);
                update_label.set_wrap(true);
                text.append(&update_label);
            }

            let mut detail = format!(
                "{}  ·  {}  ·  {}",
                entry.source_label(),
                entry.id,
                if entry.enabled { "enabled" } else { "disabled" }
            );
            if !entry.compatible {
                detail.push_str("  ·  incompatible manifest");
            }
            if self.extensions.has_errors(&entry.id) {
                detail.push_str("  ·  errors");
            }
            if entry.manifest_version == 2 {
                detail.push_str("  ·  Manifest V2");
            }
            let sub = widgets::label(&detail, "list-sub");
            sub.set_xalign(0.0);
            sub.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            text.append(&sub);

            let power = gtk4::Switch::new();
            power.set_active(entry.enabled);
            power.set_valign(gtk4::Align::Center);
            power.set_tooltip_text(Some(if entry.enabled {
                "Disable this extension"
            } else {
                "Enable this extension"
            }));

            let details = gtk4::Button::with_label("Details");
            let permissions = gtk4::Button::with_label("Permissions");
            let reload = gtk4::Button::with_label("Reload");
            let folder = gtk4::Button::with_label("Open folder");
            let remove = gtk4::Button::with_label("Remove");
            remove.add_css_class("destructive-action");

            // G7: the extension's own documents, when its manifest has them.
            let manifest = manifest::read_from(Path::new(&entry.directory)).ok();
            let popup = manifest
                .as_ref()
                .and_then(|manifest| manifest.action.as_ref())
                .and_then(|action| action.default_popup.clone());
            let options = manifest
                .as_ref()
                .and_then(|manifest| manifest.options_page.as_ref())
                .map(|options| options.page.clone());

            row_box.append(&text);
            row_box.append(&power);
            if popup.is_some() {
                let button = gtk4::Button::with_label("Popup");
                button.set_tooltip_text(Some("Open the popup document of this extension"));
                let ui = self.clone();
                let id = entry.id.clone();
                button.connect_clicked(move |_| match (ui.actions.open_document)(id.clone(), true) {
                    Ok(()) => ui.status.set_text("The popup is open"),
                    Err(problem) => ui.status.set_text(&problem),
                });
                row_box.append(&button);
            }
            if options.is_some() {
                let button = gtk4::Button::with_label("Options");
                button.set_tooltip_text(Some("Open the options page of this extension"));
                let ui = self.clone();
                let id = entry.id.clone();
                button.connect_clicked(move |_| match (ui.actions.open_document)(id.clone(), false) {
                    Ok(()) => ui.status.set_text("The options page is open"),
                    Err(problem) => ui.status.set_text(&problem),
                });
                row_box.append(&button);
            }
            row_box.append(&details);
            row_box.append(&permissions);
            if entry.update.is_some() {
                let update_button = gtk4::Button::with_label("Update");
                row_box.append(&update_button);
                let ui = self.clone();
                let entry = entry.clone();
                update_button.connect_clicked(move |_| ui.update_extension(&entry));
            }
            row_box.append(&reload);
            row_box.append(&folder);
            row_box.append(&remove);
            self.list.append(&row_box);

            {
                let ui = self.clone();
                let id = entry.id.clone();
                let name = entry.name.clone();
                power.connect_state_set(move |_, on| {
                    match ui.extensions.set_enabled(&id, on) {
                        Ok(()) => {
                            if on {
                                ui.status.set_text(&format!(
                                    "{name} is enabled: its content scripts run in the next page that matches."
                                ));
                            } else {
                                let tabs = (ui.actions.open_tabs)();
                                ui.status.set_text(&format!(
                                    "{name} is disabled and receives no further pages. {} open page(s) still run its old script until they reload.",
                                    tabs
                                ));
                            }
                            (ui.actions.changed)();
                            ui.refresh();
                        }
                        Err(error) => ui.status.set_text(&error),
                    }
                    gtk4::glib::Propagation::Stop
                });
            }
            {
                let ui = self.clone();
                let entry = entry.clone();
                details.connect_clicked(move |_| ui.show_details(&entry));
            }
            {
                let ui = self.clone();
                let entry = entry.clone();
                permissions.connect_clicked(move |_| ui.show_permissions(&entry));
            }
            {
                let ui = self.clone();
                let id = entry.id.clone();
                reload.connect_clicked(move |_| match ui.extensions.reload(&id) {
                    Ok(message) => {
                        (ui.actions.changed)();
                        ui.refresh();
                        ui.status.set_text(&message);
                    }
                    Err(error) => ui.status.set_text(&error),
                });
            }
            {
                let directory = entry.directory.clone();
                folder.connect_clicked(move |_| {
                    let opened = std::process::Command::new("xdg-open").arg(&directory).spawn();
                    if opened.is_err() {
                        tracing::warn!(%directory, "cannot open the extension folder");
                    }
                });
            }
            {
                let ui = self.clone();
                let id = entry.id.clone();
                let name = entry.name.clone();
                remove.connect_clicked(move |_| {
                    let ui2 = ui.clone();
                    let id2 = id.clone();
                    let name2 = name.clone();
                    confirm_remove(&ui.parent, &name, move || {
                        match ui2.extensions.remove(&id2) {
                            Ok(_) => {
                                (ui2.actions.changed)();
                                ui2.refresh();
                                ui2.status.set_text(&format!("{name2} removed"));
                            }
                            Err(error) => ui2.status.set_text(&error),
                        }
                    });
                });
            }
        }

        let enabled = self.extensions.enabled_count();
        let pending = self
            .extensions
            .all()
            .iter()
            .filter(|entry| entry.update.is_some())
            .count();
        let mut text = format!(
            "{enabled} of {} installed extension(s) enabled.",
            self.extensions.all().len()
        );
        if pending > 0 {
            text.push_str(&format!(" {pending} update(s) available."));
        }
        text.push_str(if self.extensions.persists() {
            " Extensions stay installed after a restart."
        } else {
            " Temporary mode: they are gone at the next start."
        });
        self.status.set_text(&text);
    }

    /// The icon of an extension, when its manifest points at a file that is
    /// really there.
    fn icon_for(&self, entry: &InstalledExtension) -> Option<gtk4::Picture> {
        let icon = entry.icon.as_deref()?;
        if !manifest::path_is_safe(icon) {
            return None;
        }
        let path = Path::new(&entry.directory).join(icon);
        if !path.is_file() {
            return None;
        }
        // `Picture` keeps the image's own ratio inside the size request by
        // default, which is what a 16 or 48 pixel icon needs here.
        let picture = gtk4::Picture::for_filename(&path);
        picture.set_size_request(32, 32);
        picture.set_tooltip_text(Some(&entry.name));
        Some(picture)
    }

    fn install_path(self: &Rc<Self>) {
        let text = self.path.text().to_string();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.status.set_text("Type the path of an extension folder or package first");
            return;
        }
        let path = Path::new(trimmed);
        self.install(path, Kind::detect(path));
    }

    fn install(self: &Rc<Self>, path: &Path, kind: Kind) {
        let developer_mode = self.developer.is_active();
        let result = match kind {
            Kind::Folder => self.extensions.install_folder(path, developer_mode),
            Kind::Zip => self.extensions.install_zip(path, developer_mode),
            Kind::Package => self.extensions.install_package(path, developer_mode),
            Kind::Unpacked => {
                if developer_mode {
                    self.extensions.load_unpacked(path)
                } else {
                    Err("Turn Developer Mode on to load an unpacked extension.".to_string())
                }
            }
        };
        match result {
            Ok(message) => {
                (self.actions.changed)();
                self.refresh();
                self.status.set_text(&message);
            }
            Err(error) => self.status.set_text(&format!("Not installed: {error}")),
        }
    }

    /// Installs the extension whose store page is in the link row.
    ///
    /// The link only names the extension. The package itself comes from the
    /// store's own download address, over HTTPS, on a worker thread, and the
    /// installer verifies its signature before it is copied into the profile.
    fn install_store(self: &Rc<Self>) {
        let text = self.store_link.text().to_string();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.status
                .set_text("Paste a Chrome Web Store or Firefox Add-ons link first");
            return;
        }
        let Some(target) = store::parse_url(trimmed) else {
            self.status.set_text(
                "That is not a Chrome Web Store or Firefox Add-ons extension page. Open the extension's page in Foxium and copy its address.",
            );
            return;
        };
        let url = match target.store {
            Store::ChromeWebStore => store::crx_url(&target.key),
            Store::FirefoxAddons => store::xpi_url(&target.key),
        };
        self.store_button.set_sensitive(false);
        self.status.set_text(&format!(
            "Downloading from the {}…",
            target.store.label()
        ));

        let ui = self.clone();
        background(
            &ui,
            move || store::fetch(&url, MAX_PACKAGE_BYTES as usize),
            move |ui, result| {
                ui.store_button.set_sensitive(true);
                let bytes = match result {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        ui.status
                            .set_text(&format!("Could not download the package: {error}"));
                        return;
                    }
                };
                match ui
                    .extensions
                    .install_download(&bytes, target.store, &target.key)
                {
                    Ok(message) => {
                        (ui.actions.changed)();
                        ui.store_link.set_text("");
                        ui.refresh();
                        ui.status.set_text(&message);
                    }
                    Err(error) => ui.status.set_text(&format!("Not installed: {error}")),
                }
            },
        );
    }

    /// Asks every store where its extension stands.
    fn check_updates(self: &Rc<Self>) {
        let requests = self.extensions.update_requests();
        if requests.is_empty() {
            self.status.set_text(
                "No installed extension came from a store, so there is nothing to check.",
            );
            return;
        }
        self.updates.set_sensitive(false);
        self.status.set_text(&format!(
            "Checking {} store extension(s)…",
            requests.len()
        ));

        let ui = self.clone();
        background(
            &ui,
            move || {
                let mut answers = Vec::new();
                for (id, request) in requests {
                    answers.push((id, update::check(&request)));
                }
                Ok(answers)
            },
            move |ui, result| {
                ui.updates.set_sensitive(true);
                let answers = match result {
                    Ok(answers) => answers,
                    Err(error) => {
                        ui.status
                            .set_text(&format!("The update check failed: {error}"));
                        return;
                    }
                };
                let mut available = 0;
                let mut up_to_date = 0;
                let mut first_error: Option<String> = None;
                for (id, answer) in answers {
                    match answer {
                        Ok(release) => {
                            if release.is_some() {
                                available += 1;
                            } else {
                                up_to_date += 1;
                            }
                            ui.extensions.record_release(&id, release);
                        }
                        Err(error) => {
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                        }
                    }
                }
                ui.refresh();
                let text = if available > 0 {
                    format!("{available} update(s) available.")
                } else if let Some(error) = first_error {
                    format!("The check failed: {error}")
                } else {
                    format!("All {up_to_date} store extension(s) are up to date.")
                };
                ui.status.set_text(&text);
            },
        );
    }

    /// Downloads and installs the update of one extension.
    fn update_extension(self: &Rc<Self>, entry: &InstalledExtension) {
        let Some(info) = entry.update.clone() else {
            return;
        };
        let id = entry.id.clone();
        let name = entry.name.clone();
        let release = update::Release {
            version: info.version.clone(),
            url: info.download_url.clone(),
        };
        self.status.set_text(&format!(
            "Downloading {} {}…",
            entry.name, info.version
        ));

        let ui = self.clone();
        background(
            &ui,
            move || update::download(&release),
            move |ui, result| {
                let bytes = match result {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        ui.status
                            .set_text(&format!("Could not download the update: {error}"));
                        return;
                    }
                };
                match ui.extensions.apply_update(&id, &bytes, false) {
                    Ok(message) => {
                        (ui.actions.changed)();
                        ui.refresh();
                        ui.status.set_text(&message);
                    }
                    Err(error) if error.starts_with("NEEDS CONSENT:") => {
                        let permissions = error
                            .trim_start_matches("NEEDS CONSENT:")
                            .trim()
                            .to_string();
                        ui.confirm_update(&name, &id, bytes, &permissions);
                    }
                    Err(error) => ui.status.set_text(&format!("Not updated: {error}")),
                }
            },
        );
    }

    /// A new permission needs a decision from the user, not a silent grant.
    fn confirm_update(self: &Rc<Self>, name: &str, id: &str, bytes: Vec<u8>, permissions: &str) {
        let dialog = gtk4::MessageDialog::builder()
            .transient_for(&self.parent)
            .modal(true)
            .message_type(gtk4::MessageType::Question)
            .buttons(gtk4::ButtonsType::None)
            .text(format!("The update of {name} asks for new permissions"))
            .secondary_text(format!(
                "It asks for: {permissions}. Nothing is installed until you agree. After the update, review what the extension can do."
            ))
            .build();
        dialog.add_button("Cancel", gtk4::ResponseType::Cancel);
        dialog.add_button("Update anyway", gtk4::ResponseType::Accept);
        let ui = self.clone();
        let id = id.to_string();
        dialog.connect_response(move |dialog, response| {
            dialog.close();
            if response != gtk4::ResponseType::Accept {
                ui.status
                    .set_text("The update was not installed; the old version stays.");
                return;
            }
            match ui.extensions.apply_update(&id, &bytes, true) {
                Ok(message) => {
                    (ui.actions.changed)();
                    ui.refresh();
                    ui.status.set_text(&message);
                }
                Err(error) => ui.status.set_text(&format!("Not updated: {error}")),
            }
        });
        dialog.present();
    }

    fn show_details(self: &Rc<Self>, entry: &InstalledExtension) {
        let mut lines: Vec<(String, String)> = vec![
            ("Name".into(), entry.name.clone()),
            ("Version".into(), entry.version.clone()),
            ("Extension ID".into(), entry.id.clone()),
            (
                "Manifest version".into(),
                entry.manifest_version.to_string(),
            ),
            ("Source".into(), entry.source_label()),
            (
                "Store".into(),
                entry
                    .store
                    .map(|store| store.label().to_string())
                    .unwrap_or_else(|| "none".into()),
            ),
            (
                "Upstream id".into(),
                entry.upstream_id.clone().unwrap_or_else(|| "none".into()),
            ),
            ("Installed".into(), crate::views::format_time(entry.installed_at)),
            ("Folder".into(), entry.directory.clone()),
            (
                "State".into(),
                if entry.enabled {
                    "enabled".to_string()
                } else {
                    "disabled".to_string()
                },
            ),
            (
                "Background".into(),
                match self.extensions.background_state(&entry.id) {
                    crate::extensions::runtime::State::Running => "running".to_string(),
                    crate::extensions::runtime::State::Failed(problem) => {
                        format!("failed: {problem}")
                    }
                    crate::extensions::runtime::State::Stopped => {
                        "stopped (no background script, or not started)".to_string()
                    }
                    other => other.label().to_string(),
                },
            ),
            (
                "Trust".into(),
                if entry.developer_mode {
                    "unsigned local code, loaded in Developer Mode".to_string()
                } else {
                    "signed package, verified by Foxium before installation".to_string()
                },
            ),
            (
                "Update".into(),
                match &entry.update {
                    Some(info) => {
                        let mut text = format!(
                            "{} available (checked {})",
                            info.version,
                            crate::views::format_time(info.checked_at)
                        );
                        if !info.permissions_added.is_empty() {
                            text.push_str(&format!(
                                "; asks for {}",
                                info.permissions_added.join(", ")
                            ));
                        }
                        text
                    }
                    None => "none".to_string(),
                },
            ),
            (
                "Compatibility".into(),
                if entry.compatible && entry.warnings.is_empty() {
                    "supported by this build".to_string()
                } else {
                    "supported with warnings".to_string()
                },
            ),
            (
                "Permissions".into(),
                permission_list(&entry.effective_permissions()),
            ),
            (
                "Host permissions".into(),
                permission_list(&entry.effective_host_permissions()),
            ),
            (
                "Granted by you".into(),
                if entry.granted_permissions.is_empty() && entry.granted_host_permissions.is_empty() {
                    "nothing optional".to_string()
                } else {
                    let mut all = entry.granted_permissions.clone();
                    all.extend(entry.granted_host_permissions.iter().cloned());
                    all.join(", ")
                },
            ),
        ];
        if !entry.description.is_empty() {
            lines.insert(2, ("Description".into(), entry.description.clone()));
        }
        let manifest_file = manifest::read_from(Path::new(&entry.directory)).ok();
        // G7.1: what the manifest says about the developer, the documents and
        // the permissions the extension may ask for later.
        let directory = Path::new(&entry.directory).to_path_buf();
        let present = |path: &str| {
            manifest::path_is_safe(path) && directory.join(path).is_file()
        };
        let popup = manifest_file
            .as_ref()
            .and_then(|manifest| manifest.action.as_ref())
            .and_then(|action| action.default_popup.clone())
            .filter(|path| present(path));
        let options = manifest_file
            .as_ref()
            .and_then(|manifest| manifest.options_page.as_ref())
            .map(|options| options.page.clone())
            .filter(|path| present(path));
        let author = manifest_file
            .as_ref()
            .and_then(|manifest| manifest.author.clone())
            .filter(|author| !author.trim().is_empty());
        let optional = manifest_file
            .as_ref()
            .map(|manifest| {
                let mut all = manifest.optional_permissions.clone();
                all.extend(manifest.optional_host_permissions.iter().cloned());
                all
            })
            .unwrap_or_default();
        lines.insert(3, (
            "Developer".into(),
            author.unwrap_or_else(|| "not named by the extension".into()),
        ));
        lines.push((
            "Popup".into(),
            popup
                .clone()
                .unwrap_or_else(|| "none declared".into()),
        ));
        lines.push((
            "Options page".into(),
            options
                .clone()
                .unwrap_or_else(|| "none declared".into()),
        ));
        lines.push((
            "May ask for later".into(),
            if optional.is_empty() {
                "nothing optional".to_string()
            } else {
                optional.join(", ")
            },
        ));
        let manifest_note = manifest_file
            .as_ref()
            .map(|manifest| {
                let background = match manifest.background.as_ref() {
                    Some(background) if background.service_worker.is_some() => {
                        // G8 Update 3: a Manifest V3 worker runs in the worker
                        // context, separately from the content scripts.
                        "a service worker".to_string()
                    }
                    Some(background) => {
                        format!("{} background script(s)", background.scripts.len())
                    }
                    None => "no background".to_string(),
                };
                format!(
                    "Manifest V{} · {} content script group(s) · {}",
                    manifest.manifest_version,
                    manifest.content_scripts.len(),
                    background
                )
            })
            .unwrap_or_else(|| "manifest unreadable".to_string());
        lines.push(("Manifest".into(), manifest_note));

        let mut lines = lines;
        let state = self.extensions.action_state(&entry.id);
        if !state.badge.is_empty() || !state.title.is_empty() {
            lines.push((
                "Action".into(),
                format!("badge {:?}, title {:?}", state.badge, state.title),
            ));
        }
        for warning in &entry.warnings {
            lines.push(("Warning".into(), warning.clone()));
        }
        let errors = self.extensions.errors_for(&entry.id);
        if errors.is_empty() {
            lines.push(("Errors".into(), "none".into()));
        } else {
            for error in &errors {
                lines.push(("Error".into(), error.clone()));
            }
        }

        self.details_window(entry, &lines, popup.as_deref(), options.as_deref());
    }

    /// G7.1: the extension information window.
    ///
    /// It shows what is really installed: the manifest's own data, the state,
    /// the permissions, the folder and the update. Every button in its action
    /// bar does the same work as the matching button of the manager row, so it
    /// is a full view of one extension and not a read-only card.
    fn details_window(
        self: &Rc<Self>,
        entry: &InstalledExtension,
        lines: &[(String, String)],
        popup: Option<&str>,
        options: Option<&str>,
    ) {
        let window = gtk4::Window::builder()
            .title(format!("{} — details", entry.name))
            .transient_for(&self.parent)
            .default_width(760)
            .default_height(640)
            .build();
        window.add_css_class("list-window");
        let header = gtk4::HeaderBar::new();
        header.add_css_class("foxium-headerbar");
        window.set_titlebar(Some(&header));

        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(14);
        body.set_margin_end(14);
        for (label, value) in lines {
            let row = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
            let name = widgets::label(label, "list-sub");
            name.set_xalign(0.0);
            let text = widgets::label(value, "list-title");
            text.set_xalign(0.0);
            text.set_selectable(true);
            text.set_wrap(true);
            row.append(&name);
            row.append(&text);
            body.append(&row);
        }
        let scroll = gtk4::ScrolledWindow::new();
        scroll.set_child(Some(&body));
        scroll.set_vexpand(true);
        body.set_valign(gtk4::Align::Start);

        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        actions.set_margin_top(8);
        actions.set_margin_bottom(10);
        actions.set_margin_start(14);
        actions.set_margin_end(14);
        actions.set_hexpand(false);

        let power = gtk4::Switch::new();
        power.set_active(entry.enabled);
        power.set_valign(gtk4::Align::Center);
        let power_label = widgets::label(
            if entry.enabled { "Enabled" } else { "Disabled" },
            "list-sub",
        );
        actions.append(&power);
        actions.append(&power_label);

        let status = widgets::label("", "list-sub");
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_margin_start(14);
        status.set_margin_end(14);
        status.set_margin_bottom(10);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.append(&scroll);
        root.append(&actions);
        root.append(&status);
        window.set_child(Some(&root));

        if let Some(path) = popup {
            let button = gtk4::Button::with_label("Open popup");
            button.set_tooltip_text(Some(path));
            let ui = self.clone();
            let id = entry.id.clone();
            let status = status.clone();
            button.connect_clicked(move |_| match (ui.actions.open_document)(id.clone(), true) {
                Ok(()) => status.set_text("The popup is open"),
                Err(problem) => status.set_text(&problem),
            });
            actions.append(&button);
        }
        if let Some(path) = options {
            let button = gtk4::Button::with_label("Open options");
            button.set_tooltip_text(Some(path));
            let ui = self.clone();
            let id = entry.id.clone();
            let status = status.clone();
            button.connect_clicked(move |_| match (ui.actions.open_document)(id.clone(), false) {
                Ok(()) => status.set_text("The options page is open"),
                Err(problem) => status.set_text(&problem),
            });
            actions.append(&button);
        }

        let permissions = gtk4::Button::with_label("Permissions");
        {
            let ui = self.clone();
            let entry = entry.clone();
            let status = status.clone();
            permissions.connect_clicked(move |_| {
                ui.show_permissions(&entry);
                status.set_text("The permission page is open");
            });
        }
        actions.append(&permissions);

        let reload = gtk4::Button::with_label("Reload");
        {
            let ui = self.clone();
            let id = entry.id.clone();
            let status = status.clone();
            reload.connect_clicked(move |_| match ui.extensions.reload(&id) {
                Ok(message) => {
                    (ui.actions.changed)();
                    status.set_text(&message);
                }
                Err(error) => status.set_text(&error),
            });
        }
        actions.append(&reload);

        let folder = gtk4::Button::with_label("Open folder");
        {
            let status = status.clone();
            let directory = entry.directory.clone();
            folder.connect_clicked(move |_| {
                if std::process::Command::new("xdg-open")
                    .arg(&directory)
                    .spawn()
                    .is_err()
                {
                    status.set_text(&format!("Foxium cannot open {directory}"));
                    return;
                }
                status.set_text("The extension folder is open");
            });
        }
        actions.append(&folder);

        let remove = gtk4::Button::with_label("Remove");
        remove.add_css_class("destructive-action");
        {
            let ui = self.clone();
            let id = entry.id.clone();
            let name = entry.name.clone();
            let status = status.clone();
            let window = window.clone();
            remove.connect_clicked(move |_| {
                let ui2 = ui.clone();
                let id2 = id.clone();
                let name2 = name.clone();
                let window = window.clone();
                let status = status.clone();
                confirm_remove(&ui.parent, &name, move || {
                    match ui2.extensions.remove(&id2) {
                        Ok(_) => {
                            (ui2.actions.changed)();
                            ui2.refresh();
                            window.close();
                        }
                        Err(error) => status.set_text(&error),
                    }
                });
            });
        }
        actions.append(&remove);

        let close = gtk4::Button::with_label("Close");
        {
            let window = window.clone();
            close.connect_clicked(move |_| window.close());
        }
        actions.append(&close);

        {
            let ui = self.clone();
            let id = entry.id.clone();
            let name = entry.name.clone();
            let power_label = power_label.clone();
            let status = status.clone();
            power.connect_state_set(move |_, on| {
                match ui.extensions.set_enabled(&id, on) {
                    Ok(()) => {
                        power_label.set_text(if on { "Enabled" } else { "Disabled" });
                        status.set_text(if on {
                            "Enabled: its content scripts run in the next page that matches."
                        } else {
                            "Disabled: its windows are closed and it receives no page."
                        });
                        (ui.actions.changed)();
                        ui.refresh();
                    }
                    Err(error) => {
                        status.set_text(&error);
                        let _ = &name;
                    }
                }
                gtk4::glib::Propagation::Stop
            });
        }

        window.present();
    }

    /// G6.5: the permission page of one extension.
    ///
    /// It shows what the extension was installed with, what it may ask for, and
    /// a switch for each optional permission the user can give or take back.
    /// Every row says in plain words what the permission allows. Nothing here
    /// is a placeholder: a switch changes the registry and the running contexts.
    fn show_permissions(self: &Rc<Self>, entry: &InstalledExtension) {
        let window = gtk4::Window::builder()
            .title(format!("{} — permissions", entry.name))
            .transient_for(&self.parent)
            .default_width(720)
            .default_height(620)
            .build();
        window.add_css_class("list-window");
        let header = gtk4::HeaderBar::new();
        header.add_css_class("foxium-headerbar");
        window.set_titlebar(Some(&header));

        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(14);
        body.set_margin_end(14);
        let status = widgets::label("", "list-sub");
        status.set_xalign(0.0);
        status.set_wrap(true);
        let scroll = gtk4::ScrolledWindow::new();
        scroll.set_child(Some(&body));
        // The scroll takes the room: a ScrolledWindow in a box does not expand
        // by itself, and the page would show only its first line.
        scroll.set_vexpand(true);
        body.set_valign(gtk4::Align::Start);
        status.set_margin_start(14);
        status.set_margin_end(14);
        status.set_margin_bottom(8);
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.set_vexpand(true);
        root.append(&scroll);
        root.append(&status);
        window.set_child(Some(&root));

        let page = Rc::new(PermissionPage {
            extensions: self.extensions.clone(),
            id: entry.id.clone(),
            body: body.clone(),
            status: status.clone(),
            changed: self.actions.changed.clone(),
        });
        page.rebuild();
        window.present();
    }

    /// A small read-only window with label/value rows.
    fn info_window(self: &Rc<Self>, title: &str, lines: &[(String, String)]) {
        let window = gtk4::Window::builder()
            .title(title)
            .transient_for(&self.parent)
            .default_width(680)
            .default_height(560)
            .build();
        window.add_css_class("list-window");
        let header = gtk4::HeaderBar::new();
        header.add_css_class("foxium-headerbar");
        window.set_titlebar(Some(&header));

        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        body.set_margin_top(12);
        body.set_margin_bottom(12);
        body.set_margin_start(14);
        body.set_margin_end(14);
        for (label, value) in lines {
            let row = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
            let name = widgets::label(label, "list-sub");
            name.set_xalign(0.0);
            let text = widgets::label(value, "list-title");
            text.set_xalign(0.0);
            text.set_selectable(true);
            text.set_wrap(true);
            row.append(&name);
            row.append(&text);
            body.append(&row);
        }
        let scroll = gtk4::ScrolledWindow::new();
        scroll.set_child(Some(&body));
        window.set_child(Some(&scroll));
        window.present();
    }
}

/// G6.5: the permission page of one extension.
///
/// It is rebuilt from the registry after every switch, so it never shows a
/// state the browser does not have.
struct PermissionPage {
    extensions: Rc<Extensions>,
    id: String,
    body: gtk4::Box,
    status: gtk4::Label,
    changed: Rc<dyn Fn()>,
}

impl PermissionPage {
    fn rebuild(self: &Rc<Self>) {
        while let Some(child) = self.body.first_child() {
            self.body.remove(&child);
        }
        let report = match self.extensions.permission_report(&self.id) {
            Ok(report) => report,
            Err(problem) => {
                self.body.append(&widgets::label(&problem, "list-sub"));
                return;
            }
        };
        let title = widgets::label(
            &format!("{} {} — what it may do", report.name, self.version_label()),
            "list-title",
        );
        title.set_xalign(0.0);
        self.body.append(&title);

        self.plain_section(
            "Installed with (required)",
            &report.required,
            &report.required_origins,
            "This extension asked for no permission when you installed it.",
        );
        self.optional_section(&report);

        let note = widgets::label(
            "These are the permissions its manifest lists. A permission is given only when you choose it here, or when you answer a question the extension asks. Foxium never grants one on its own.",
            "list-sub",
        );
        note.set_xalign(0.0);
        note.set_wrap(true);
        self.body.append(&note);

        let entry = self.extensions.get(&self.id);
        if let Some(entry) = &entry {
            for warning in &entry.warnings {
                let line = widgets::label(&format!("Warning: {warning}"), "list-sub");
                line.set_xalign(0.0);
                line.set_wrap(true);
                self.body.append(&line);
            }
            if !entry.pending_permissions().is_empty() {
                let line = widgets::label(
                    &format!(
                        "The next update asks for new permissions: {}",
                        entry.pending_permissions().join(", ")
                    ),
                    "list-sub",
                );
                line.set_xalign(0.0);
                line.set_wrap(true);
                self.body.append(&line);
            }
        }
    }

    fn version_label(&self) -> String {
        self.extensions
            .get(&self.id)
            .map(|entry| entry.version)
            .unwrap_or_default()
    }

    /// A section that lists permissions the user cannot change.
    fn plain_section(
        self: &Rc<Self>,
        heading: &str,
        names: &[String],
        origins: &[String],
        empty: &str,
    ) {
        let head = widgets::label(heading, "list-sub");
        head.set_xalign(0.0);
        self.body.append(&head);
        if names.is_empty() && origins.is_empty() {
            let none = widgets::label(empty, "list-sub");
            none.set_xalign(0.0);
            none.set_wrap(true);
            self.body.append(&none);
            return;
        }
        for name in names {
            self.body.append(&permission_row(name, permissions::describe(name)));
        }
        for origin in origins {
            self.body
                .append(&permission_row(origin, &permissions::describe_origin(origin)));
        }
    }

    /// A section with one switch for each optional permission.
    fn optional_section(self: &Rc<Self>, report: &crate::extension_host::PermissionReport) {
        let head = widgets::label("Optional permissions", "list-sub");
        head.set_xalign(0.0);
        self.body.append(&head);
        if !report.has_optional() {
            let none = widgets::label(
                "This extension asks for nothing more: its manifest has no optional permission.",
                "list-sub",
            );
            none.set_xalign(0.0);
            none.set_wrap(true);
            self.body.append(&none);
            return;
        }
        let mut rows: Vec<(String, String, bool)> = Vec::new();
        for name in &report.optional {
            rows.push((
                name.clone(),
                permissions::describe(name).to_string(),
                report.granted.iter().any(|have| have == name),
            ));
        }
        for origin in &report.optional_origins {
            rows.push((
                origin.clone(),
                permissions::describe_origin(origin),
                report.granted_origins.iter().any(|have| have == origin),
            ));
        }
        for (item, text, granted) in rows {
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            row.set_margin_top(2);
            let texts = permission_row(&item, &text);
            texts.set_hexpand(true);
            row.append(&texts);
            let switch = gtk4::Switch::new();
            switch.set_active(granted);
            switch.set_valign(gtk4::Align::Center);
            let state = if granted {
                "allowed by you"
            } else {
                "not allowed"
            };
            switch.set_tooltip_text(Some(&format!("{item}: {state}")));
            let ui = self.clone();
            switch.connect_state_set(move |_, wanted| {
                match ui.extensions.set_permission(&ui.id, &item, wanted) {
                    Ok(()) => {
                        ui.status.set_text(&if wanted {
                            format!("{item} is allowed now")
                        } else {
                            format!("{item} is not allowed any more")
                        });
                        (ui.changed)();
                    }
                    Err(problem) => ui.status.set_text(&format!("Not changed: {problem}")),
                }
                // The page is rebuilt after this signal, never inside it.
                let page = ui.clone();
                gtk4::glib::idle_add_local_once(move || page.rebuild());
                gtk4::glib::Propagation::Stop
            });
            row.append(&switch);
            self.body.append(&row);
        }
    }
}

/// One permission name and what it allows.
fn permission_row(name: &str, text: &str) -> gtk4::Box {
    let row = gtk4::Box::new(gtk4::Orientation::Vertical, 1);
    let title = widgets::label(name, "list-title");
    title.set_xalign(0.0);
    title.set_selectable(true);
    let sub = widgets::label(text, "list-sub");
    sub.set_xalign(0.0);
    sub.set_wrap(true);
    row.append(&title);
    row.append(&sub);
    row
}

/// Asks the user about the permissions an extension requested.
///
/// `answer` gets the decision. Closing the question counts as a denial, so a
/// call can never wait for an answer that will not come.
#[allow(deprecated)]
pub fn ask_permission(
    parent: &impl gtk4::prelude::IsA<gtk4::Window>,
    title: &str,
    body: &str,
    answer: impl Fn(bool) + 'static,
) {
    let dialog = gtk4::MessageDialog::builder()
        .transient_for(parent)
        .modal(true)
        .message_type(gtk4::MessageType::Question)
        .buttons(gtk4::ButtonsType::None)
        .text(title)
        .secondary_text(body)
        .build();
    dialog.set_title(Some(title));
    dialog.add_button("Deny", gtk4::ResponseType::No);
    dialog.add_button("Allow", gtk4::ResponseType::Yes);
    // The first response is the answer. Closing the dialog emits a second one
    // (`DeleteEvent`), and a dialog that closes itself after a click would deny
    // what the user just allowed; the flag keeps the first one, and a window
    // that the user closes counts as a denial.
    let answered = std::cell::Cell::new(false);
    dialog.connect_response(move |dialog, response| {
        if answered.replace(true) {
            return;
        }
        let allowed = response == gtk4::ResponseType::Yes;
        answer(allowed);
        dialog.destroy();
    });
    dialog.present();
}

/// A permission list as one line, or "none".
fn permission_list(permissions: &[String]) -> String {
    if permissions.is_empty() {
        "none".to_string()
    } else {
        permissions.join(", ")
    }
}

/// Runs `work` on a worker thread and `done` on the GTK thread with its answer.
///
/// The answer travels over an `async_channel`: the thread never touches a GTK
/// object, and the main context is only woken when there is something to show.
fn background<T, F, D>(ui: &Rc<Ui>, work: F, done: D)
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
    D: FnOnce(&Rc<Ui>, Result<T, String>) + 'static,
{
    let (sender, receiver) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let answer = work();
        let _ = sender.send_blocking(answer);
    });
    let ui = ui.clone();
    gtk4::glib::spawn_future_local(async move {
        let answer = receiver.recv().await.unwrap_or_else(|_| {
            Err("the background task stopped before it answered".to_string())
        });
        done(&ui, answer);
    });
}

/// Asks before an extension is removed. Removal deletes files, so it never
/// happens on a single click.
#[allow(deprecated)]
fn confirm_remove(parent: &gtk4::Window, name: &str, confirmed: impl Fn() + 'static) {
    let dialog = gtk4::MessageDialog::builder()
        .transient_for(parent)
        .modal(true)
        .message_type(gtk4::MessageType::Question)
        .buttons(gtk4::ButtonsType::None)
        .text(format!("Remove {name}?"))
        .secondary_text(
            "Its files, its stored data and its place in the list are deleted. An unpacked folder stays where it is.",
        )
        .build();
    dialog.add_button("Cancel", gtk4::ResponseType::Cancel);
    dialog.add_button("Remove", gtk4::ResponseType::Accept);
    dialog.connect_response(move |dialog, response| {
        dialog.close();
        if response == gtk4::ResponseType::Accept {
            confirmed();
        }
    });
    dialog.present();
}

/// Opens a chooser and calls `chosen` with the selected path.
///
/// `FileChooserDialog` is deprecated in GTK 4.10, and the newer `FileDialog`
/// needs a feature this build does not enable; the dialog works everywhere.
#[allow(deprecated)]
fn choose(
    parent: &gtk4::Window,
    action: gtk4::FileChooserAction,
    title: &str,
    chosen: impl Fn(&Path) + 'static,
) {
    let dialog = gtk4::FileChooserDialog::builder()
        .transient_for(parent)
        .modal(true)
        .title(title)
        .action(action)
        .build();
    dialog.add_button("Cancel", gtk4::ResponseType::Cancel);
    dialog.add_button("Open", gtk4::ResponseType::Accept);
    dialog.connect_response(move |dialog, response| {
        if response == gtk4::ResponseType::Accept {
            if let Some(path) = dialog.file().and_then(|file| file.path()) {
                chosen(&path);
            }
        }
        dialog.close();
    });
    dialog.present();
}
