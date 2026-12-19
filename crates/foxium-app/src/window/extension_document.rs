//! G7: an extension's own documents — its popup and its options page.
//!
//! A document is a real web document: its own HTML, CSS and JavaScript, its own
//! JavaScript context and its own engine process. It is not a GTK label and not
//! a preview. Foxium starts a second `foxium-host`, gives it a small window, and
//! loads the document from the extension's own folder through the engine's
//! asset hook, exactly as a page loads an extension file.
//!
//! The document reaches the browser through the same `chrome.*` bridge a
//! content script uses. The capability token of the injection ties every call
//! to this document, this extension and this origin.

use std::rc::Rc;

use gtk4::prelude::*;
use serde_json::Value;

use crate::engine::{host_binary, Engine};
use crate::extensions::bridge;
use crate::input;
use foxium_engine::protocol::KeyState;
use crate::window::extension_api::{self, Caller};
use crate::window::BrowserWindow;

use foxium_engine::host_client::{SlotEvent, ViewportRequest};

/// The first surface id of a document. Browser tabs are far below it, so a
/// document can never be mistaken for a tab.
const FIRST_SURFACE: u64 = 1_000_000;

/// One open extension document.
pub(super) struct Document {
    pub(super) extension_id: String,
    pub(super) surface_id: u64,
    /// The address the engine serves the document from.
    pub(super) url: String,
    token: String,
    prelude: String,
    window: gtk4::Window,
    engine: Rc<Engine>,
    /// The widget the engine's window covers. It takes the keyboard for the
    /// document: a window with no focusable child receives no key event.
    area: gtk4::DrawingArea,
    /// The extension folder the document and its files come from.
    directory: std::path::PathBuf,
    /// The files the document may load, as the asset table sees them.
    files: Vec<String>,
    /// The size the window asked for, used until GTK has allocated a real one.
    default_size: (i32, i32),
    /// True once the tab and the asset grant exist in the host.
    opened: std::cell::Cell<bool>,
    /// True once the document itself was asked to load.
    navigated: std::cell::Cell<bool>,

    /// The keys this document has been sent, so a release follows its press.
    pressed: std::cell::RefCell<input::Pressed>,
    /// AltGr is a modifier of its own on European keyboards.
    alt_graph: std::cell::Cell<bool>,
    /// True once the window and its host are on their way out.
    closed: std::cell::Cell<bool>,
    /// An action popup vanishes when the user presses Escape.
    popup: bool,
}

impl BrowserWindow {
    /// Opens the document `path` of `entry`. `popup` picks a small panel for an
    /// action popup; otherwise the document gets an ordinary window.
    pub(super) fn open_extension_document(
        self: &Rc<Self>,
        entry: &crate::extensions::InstalledExtension,
        path: &str,
        popup: bool,
    ) -> Result<(), String> {
        let directory = std::path::PathBuf::from(&entry.directory);
        let file = directory.join(path);
        if !file.is_file() {
            return Err(format!("Foxium: {path} is not in the extension"));
        }
        // A document that is already open comes to the front. A second host for
        // the same page would show the same data twice and cost a process.
        let open = self
            .documents
            .borrow()
            .iter()
            .find(|document| {
                !document.closed.get()
                    && document.extension_id == entry.id
                    && document.url.ends_with(&format!("/{}", path.trim_start_matches('/')))
            })
            .cloned();
        if let Some(document) = open {
            document.window.present();
            return Ok(());
        }
        self.documents
            .borrow_mut()
            .retain(|document| !document.closed.get());

        let surface_id = FIRST_SURFACE + self.document_counter.get() + 1;
        self.document_counter.set(self.document_counter.get() + 1);

        let (engine, receiver) = Engine::new(host_binary(), self.engine_dir.clone());
        let engine = Rc::new(engine);
        let (title, width, height) = if popup {
            (
                format!("{} — popup", entry.name),
                420,
                560,
            )
        } else {
            (format!("{} — options", entry.name), 900, 700)
        };
        let window = gtk4::Window::builder()
            .title(&title)
            .default_width(width)
            .default_height(height)
            .resizable(!popup)
            // The window takes the keyboard itself. It holds one page and no
            // focusable GTK child, so a window that cannot take focus receives
            // no key event at all, and the document could not be typed into.
            .focusable(true)
            .transient_for(&self.window)
            .build();
        if popup {
            window.set_decorated(false);
        }
        // The window belongs to the same GTK application as the browser: an
        // application window takes the keyboard focus, and a window outside the
        // application does not.
        window.set_application(self.window.application().as_ref());
        let area = gtk4::DrawingArea::new();
        area.set_vexpand(true);
        area.set_hexpand(true);
        area.set_focusable(true);
        area.set_can_focus(true);
        window.set_child(Some(&area));

        // The capability of this document: one token, this surface, this origin.
        let files = extension_files(&directory);
        let (spec, token, document_url) = {
            let assets_root = format!("http://127.0.0.1:{}/x/", foxium_engine::assets::PORT);
            let provisional = format!("{assets_root}preview/{path}");
            let (spec, token) = self
                .extensions
                .document_capability(&entry.id, surface_id, &provisional)?;
            let url = format!("{}{}", foxium_engine::assets::base(&token), path);
            (spec, token, url)
        };
        let prelude = bridge::prelude(&spec);
        let document = Rc::new(Document {
            extension_id: entry.id.clone(),
            surface_id,
            url: document_url.clone(),
            token: token.clone(),
            prelude,
            window: window.clone(),
            area: area.clone(),
            engine: engine.clone(),
            directory: directory.clone(),
            files: files.clone(),
            default_size: (width, height),
            opened: std::cell::Cell::new(false),
            navigated: std::cell::Cell::new(false),
            pressed: std::cell::RefCell::new(input::Pressed::default()),
            alt_graph: std::cell::Cell::new(false),
            closed: std::cell::Cell::new(false),
            popup,
        });
        self.documents.borrow_mut().push(document.clone());

        // The surface exists only after GTK realised the window, so the engine
        // starts from the map signal, never before it.
        let this = self.clone();
        let started = Rc::new(std::cell::Cell::new(false));
        let weak = Rc::downgrade(&this);
        let document_for_map = document.clone();
        window.connect_map(move |_| {
            if started.replace(true) {
                return;
            }
            let Some(browser) = weak.upgrade() else {
                return;
            };
            if let Err(problem) = browser.start_document_host(&document_for_map) {
                browser.status.set_message(&problem);
                device_log(&problem);
                document_for_map.window.close();
            }
            let _ = &this;
        });

        // Input of the document: GTK holds the pointer grab on the toplevel and
        // the host window is input-transparent, so the app forwards every event
        // to the document's own engine, exactly as it does for a page.
        {
            let base = document.clone();
            let area_for_input = area.clone();
            let window_for_input = window.clone();
            let motion = gtk4::EventControllerMotion::new();
            let document = base.clone();
            let area = area_for_input.clone();
            let window_for_point = window_for_input.clone();
            motion.connect_motion(move |_, x, y| {
                if let Some((x, y)) = document_point(&area, &window_for_point, x, y) {
                    document.engine.pointer_move(document.surface_id, x, y);
                }
            });
            motion.set_propagation_phase(gtk4::PropagationPhase::Capture);
            window.add_controller(motion);

            let click = gtk4::GestureClick::new();
            click.set_button(0);
            let document = base.clone();
            let area = area_for_input.clone();
            let window_for_point = window_for_input.clone();
            click.connect_pressed(move |gesture, _, x, y| {
                if let Some((x, y)) = document_point(&area, &window_for_point, x, y) {
                    document.engine.send_page_focus(document.surface_id, true);
                    document.engine.pointer_button(
                        document.surface_id,
                        gesture.current_button(),
                        true,
                        x,
                        y,
                    );
                }
            });
            let document = base.clone();
            let area = area_for_input.clone();
            let window_for_point = window_for_input.clone();
            click.connect_released(move |gesture, _, x, y| {
                if let Some((x, y)) = document_point(&area, &window_for_point, x, y) {
                    document.engine.pointer_button(
                        document.surface_id,
                        gesture.current_button(),
                        false,
                        x,
                        y,
                    );
                }
            });
            click.set_propagation_phase(gtk4::PropagationPhase::Capture);
            window.add_controller(click);

            // Keyboard of the document: the window has the focus, so every key
            // goes to the document's own engine, as it does for a page. Typing
            // in a popup field, Tab between controls and Enter on a button all
            // work through this path.
            let keys = gtk4::EventControllerKey::new();
            let document = base.clone();
            keys.connect_key_pressed(move |_, key, _, state| {
                if document.closed.get() {
                    return gtk4::glib::Propagation::Stop;
                }
                if document.popup && key == gtk4::gdk::Key::Escape {
                    document.close();
                    return gtk4::glib::Propagation::Stop;
                }
                if document.forward_key(KeyState::Down, key, state) {
                    return gtk4::glib::Propagation::Stop;
                }
                gtk4::glib::Propagation::Proceed
            });
            keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
            // The controller sits on the widget that holds the keyboard focus:
            // the window itself is not in the focus chain of a key event.
            area_for_input.add_controller(keys);

            let releases = gtk4::EventControllerKey::new();
            let document = base.clone();
            releases.connect_key_released(move |_, key, _, state| {
                document.forward_key(KeyState::Up, key, state);
            });
            releases.set_propagation_phase(gtk4::PropagationPhase::Capture);
            area_for_input.add_controller(releases);

            // The window that has the focus owns the keyboard, and the document
            // is told so: a field that lost focus must stop taking keys.
            let document = base.clone();
            let window_for_focus = window_for_input.clone();
            let focus = gtk4::EventControllerFocus::new();
            let document_for_lost = document.clone();
            let window_for_gain = window_for_focus.clone();
            focus.connect_enter(move |_| {
                let _ = document_for_lost
                    .engine
                    .send_page_focus(document_for_lost.surface_id, true);
            });
            let document_for_lost = base.clone();
            focus.connect_leave(move |_| {
                let _ = document_for_lost
                    .engine
                    .send_page_focus(document_for_lost.surface_id, false);
            });
            window_for_gain.add_controller(focus);
        }

        // A close takes the host out of the window first, then stops it, then
        // destroys the window. In that order GDK never tears down a surface with
        // a foreign child inside it, which is what aborts the process in
        // `_gdk_surface_destroy_hierarchy`. The window manager's close button,
        // Escape and the manager's cleanup all go through `Document::close`.
        {
            let document = document.clone();
            window.connect_close_request(move |_| {
                document.close();
                gtk4::glib::Propagation::Stop
            });
        }

        // The window is on screen before the host paints, so the user sees the
        // panel at once instead of a hole that fills in later.
        // The document has the keyboard from the first moment. GTK sends a key
        // to the focused widget of the active window; a window whose child is
        // never focused drops every key. The map and activation signals are
        // connected before `present`, because `present` maps the window inside
        // its own call and the signal would then arrive too late.
        {
            let area = area.clone();
            window.connect_map(move |_| {
                area.grab_focus();
            });
        }
        {
            let area = area.clone();
            window.connect_notify_local(Some("is-active"), move |window, _| {
                if window.is_active() {
                    area.grab_focus();
                }
            });
        }
        window.present();
        {
            let area = area.clone();
            gtk4::glib::idle_add_local_once(move || {
                area.grab_focus();
            });
        }

        // Every event of this host belongs to this document.
        let browser = self.clone();
        let document_events = document.clone();
        gtk4::glib::spawn_future_local(async move {
            while let Ok(event) = receiver.recv().await {
                browser.on_document_event(&document_events, event);
            }
        });
        Ok(())
    }

    /// Starts the host of one document and attaches its window.
    ///
    /// The page itself is created when the host says it is ready: a write
    /// before that has no connection to go to.
    fn start_document_host(self: &Rc<Self>, document: &Rc<Document>) -> Result<(), String> {
        let request = document_viewport(document).ok_or("Foxium: the document window has no surface yet")?;
        document
            .engine
            .start(request)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Creates the page of a document, grants its files and loads it.
    fn open_document_page(self: &Rc<Self>, document: &Rc<Document>) {
        if document.opened.replace(true) {
            return;
        }
        let result = (|| -> Result<(), String> {
            document
                .engine
                .create_tab(document.surface_id, None)
                .map_err(|error| error.to_string())?;
            document
                .engine
                .register_assets(
                    document.surface_id,
                    &document.token,
                    &document.directory.to_string_lossy(),
                    &document.files,
                )
                .map_err(|error| error.to_string())?;
            // The API of the document is its first script: the engine puts it
            // into the document it serves, so a script of the popup finds
            // `chrome` before it runs, as it does in Chrome.
            document
                .engine
                .set_start_script(document.surface_id, &document.prelude)
                .map_err(|error| error.to_string())?;
            // The document is navigated when the first empty page has finished:
            // a load sent before the page exists in the engine is dropped, and
            // the panel stayed white.
            Ok(())
        })();
        if let Err(problem) = result {
            document.opened.set(false);
            self.status.set_message(&problem);
            tracing::warn!(%problem, "the document of an extension did not open");
            document.window.close();
            return;
        }
        // The allocation is real one idle after the map, so the page gets the
        // true size then and not the 200 x 200 of a window that just appeared.
        let document = document.clone();
        gtk4::glib::idle_add_local_once(move || {
            if let Some(request) = document_viewport(&document) {
                document.engine.set_viewport(request);
            }
        });
    }

    /// Sends the current size of the panel to the document's engine.
    fn resize_document(&self, document: &Rc<Document>) {
        if !document.opened.get() {
            return;
        }
        if let Some(request) = document_viewport(document) {
            document.engine.set_viewport(request);
        }
    }

    /// One event of a document's host.
    fn on_document_event(self: &Rc<Self>, document: &Rc<Document>, event: SlotEvent) {
        match event {
            SlotEvent::Ready { .. } => self.open_document_page(document),
            SlotEvent::UrlChanged { .. } => self.resize_document(document),
            SlotEvent::FirstFrame { .. } => self.resize_document(document),
            SlotEvent::LoadStatus { status, .. } => {
                // `HeadParsed` is the first moment a script can run in the new
                // document, so the API is there before the document's own
                // scripts are. `Complete` catches a document that was already
                // parsed when the injection arrived.
                if status == foxium_engine::protocol::LoadState::HeadParsed {
                    return;
                }
                if status != foxium_engine::protocol::LoadState::Complete {
                    return;
                }
                if !document.navigated.replace(true) {
                    // The page the host made is empty; the document itself is
                    // loaded now that the engine is ready to serve it.
                    if let Err(error) = document.engine.navigate(document.surface_id, &document.url) {
                        self.status.set_message(&error.to_string());
                    }
                }
            }
            SlotEvent::Console { message, .. } => {
                if let Some(url) = bridge::console_call(&message) {
                    self.on_document_call(document, &url);
                    return;
                }
                tracing::debug!(extension = %document.extension_id, %message, "extension document console");
            }
            SlotEvent::ScriptError { tag, message, .. } => {
                self.extensions
                    .record_error(&format!("ext:{}", document.extension_id), &format!("{tag}: {message}"));
            }
            SlotEvent::Exited { reason, .. } => {
                // A document this app closed is not a fault: its host leaves on
                // purpose, and the status bar belongs to the browser.
                if document.closed.get() {
                    tracing::debug!(%reason, "the host of a closed document stopped");
                    return;
                }
                self.status.set_message(&format!("An extension document stopped: {reason}"));
            }
            _ => {}
        }
    }

    /// One `chrome.*` call from a document. It arrived as one console line.
    fn on_document_call(self: &Rc<Self>, document: &Rc<Document>, url: &str) {
        let Some(call) = bridge::parse_bridge_url(url) else {
            return;
        };
        tracing::debug!(api = %call.api, id = %call.request_id, "document call");
        let Some(entry) = self.extensions.get(&call.extension_id) else {
            self.answer_document(document, &call, false, bad("Foxium: unknown extension"));
            return;
        };
        if !entry.enabled {
            self.answer_document(
                document,
                &call,
                false,
                bad("Foxium: this extension is disabled"),
            );
            return;
        }
        if let Err(reason) = self
            .extensions
            .check_token(&call.token, &call.extension_id, document.surface_id, &document.url)
        {
            self.answer_document(document, &call, false, bad(&reason));
            return;
        }
        if !bridge::permitted(
            &call.api,
            &entry.effective_permissions(),
            self.extensions.has_action(&entry.id),
        ) {
            let needed = crate::window::needed_permission(&call.api);
            self.answer_document(
                document,
                &call,
                false,
                bad(&format!("Foxium: the \"{needed}\" permission is required")),
            );
            return;
        }
        if call.api == "runtime.error" {
            let message = call
                .args
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the extension script failed");
            self.extensions
                .record_error(&format!("ext:{}", entry.id), message);
            self.answer_document(document, &call, true, Value::Null);
            return;
        }
        // `runtime.sendMessage` from a document goes to its own background
        // context, as in Chrome and Firefox.
        if call.api == "runtime.sendMessage" {
            let message = call.args.get(0).cloned().unwrap_or(Value::Null);
            if !self.extensions.is_background_running(&entry.id)
                && !self.extensions.wake_background(&entry.id)
            {
                self.answer_document(
                    document,
                    &call,
                    false,
                    bad("Could not establish connection. Receiving end does not exist."),
                );
                return;
            }
            let sender = serde_json::json!({
                "id": entry.id,
                "url": document.url,
                "tab": Value::Null,
            });
            match self
                .extensions
                .deliver_to_background(&entry.id, &message, &sender)
            {
                Ok(Some(answer)) => self.answer_document(document, &call, true, answer),
                Ok(None) => self.answer_document(
                    document,
                    &call,
                    false,
                    bad("Could not establish connection. Receiving end does not exist."),
                ),
                Err(problem) => self.answer_document(document, &call, false, bad(&problem)),
            }
            self.extension_tick();
            return;
        }
        // A message from a popup or options page to the content script of a
        // tab. Ruffle's popup asks its content script for the page state this
        // way; the answer arrives later as `runtime.messageResult`.
        if call.api == "tabs.sendMessage" {
            let tab_id = call.args.get(0).and_then(Value::as_u64).unwrap_or(0);
            let message = call.args.get(1).cloned().unwrap_or(Value::Null);
            let open = self
                .model
                .borrow()
                .tabs()
                .iter()
                .any(|tab| u64::from(tab.id) == tab_id);
            if !open || !self.extensions.has_injection(tab_id, &entry.id) {
                self.answer_document(
                    document,
                    &call,
                    false,
                    bad("Could not establish connection. Receiving end does not exist."),
                );
                self.extension_tick();
                return;
            }
            let number = self.message_counter.get() + 1;
            self.message_counter.set(number);
            let delivery = format!("m{number}");
            self.pending_messages.borrow_mut().insert(
                delivery.clone(),
                crate::window::PendingAnswer::Document {
                    document: document.clone(),
                    call: call.clone(),
                },
            );
            let sender = serde_json::json!({
                "id": entry.id,
                "url": document.url,
                "tab": Value::Null,
            });
            let script = format!(
                "window.__foxiumExtDeliver && window.__foxiumExtDeliver({}, {}, {}, {});",
                bridge::json_string(&entry.id),
                bridge::json_string(&delivery),
                bridge::json_string(
                    &serde_json::to_string(&message).unwrap_or_else(|_| "null".to_string())
                ),
                bridge::json_string(&sender.to_string())
            );
            if let Err(error) = self
                .engine
                .evaluate(tab_id, &script, &format!("ext:{}", entry.id))
            {
                self.pending_messages.borrow_mut().remove(&delivery);
                self.answer_document(document, &call, false, bad(&error.to_string()));
            }
            self.extension_tick();
            return;
        }
        // The storage and permission calls of a document: the same model the
        // background context and the page bridge use.
        if call.api.starts_with("storage.") || call.api.starts_with("permissions.") {
            let first = call.args.get(0).cloned().unwrap_or(Value::Null);
            let answer = match call.api.as_str() {
                "storage.local.get" | "storage.sync.get" | "storage.session.get" => {
                    Ok(self.extensions.storage_get(&entry.id, &first))
                }
                "storage.local.set" | "storage.sync.set" => self
                    .extensions
                    .storage_set(&entry.id, &first)
                    .map(|()| Value::Null),
                "storage.local.remove" | "storage.sync.remove" => self
                    .extensions
                    .storage_remove(&entry.id, &first)
                    .map(|()| Value::Null),
                "storage.local.clear" | "storage.sync.clear" => self
                    .extensions
                    .storage_clear(&entry.id)
                    .map(|()| Value::Null),
                "permissions.contains" => self
                    .extensions
                    .permissions_contain(&entry.id, &first)
                    .map(Value::Bool),
                "permissions.getAll" => self.extensions.permissions_get_all(&entry.id),
                other => Err(format!("Foxium: {other} is not implemented in a document")),
            };
            match answer {
                Ok(value) => self.answer_document(document, &call, true, value),
                Err(message) => self.answer_document(document, &call, false, bad(&message)),
            }
            self.extension_tick();
            return;
        }
        match self.service_call(
            &entry,
            Caller::Document,
            &call.api,
            &call.args,
            &call.request_id,
        ) {
            Some(Ok(extension_api::Reply::Value(value))) => {
                self.answer_document(document, &call, true, value)
            }
            Some(Ok(extension_api::Reply::Later)) => {}
            Some(Err(message)) => self.answer_document(document, &call, false, bad(&message)),
            None => self.answer_document(
                document,
                &call,
                false,
                bad(&format!("Foxium: {} is not implemented", call.api)),
            ),
        }
        self.extension_tick();
    }

    /// Answers one document call inside the document.
    pub(super) fn answer_document(
        self: &Rc<Self>,
        document: &Rc<Document>,
        call: &bridge::BridgeCall,
        ok: bool,
        value: Value,
    ) {
        let script = bridge::response_script(
            &call.extension_id,
            &call.token,
            &call.request_id,
            ok,
            &value,
        );
        tracing::debug!(api = %call.api, ok, %script, "answer a document call");
        let tag = format!("extdoc:{}", call.extension_id);
        if let Err(error) = document.engine.evaluate(document.surface_id, &script, &tag) {
            self.extensions.record_error(&tag, &error.to_string());
        }
    }

    /// Closes the documents of every extension that is no longer enabled, so a
    /// disable or a removal leaves no window of a stopped extension on screen.
    pub(super) fn close_documents_of_disabled(self: &Rc<Self>) {
        self.documents
            .borrow()
            .iter()
            .filter(|document| {
                self.extensions
                    .get(&document.extension_id)
                    .map(|entry| !entry.enabled)
                    .unwrap_or(true)
            })
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .for_each(|document| document.close());
    }

    /// Closes every document of an extension.
    pub(super) fn close_documents_of(self: &Rc<Self>, extension_id: &str) {
        let documents: Vec<Rc<Document>> = self
            .documents
            .borrow()
            .iter()
            .filter(|document| document.extension_id == extension_id)
            .cloned()
            .collect();
        for document in documents {
            document.close();
        }
    }
}

impl Document {
    /// Closes this document: detach, stop, destroy.
    ///
    /// The order is the fix for the GDK abort. The host window is reparented to
    /// the X root and unmapped, so no foreign child sits in the GTK surface; the
    /// host is then stopped and its process reaped; only then is the window
    /// destroyed. Nothing is hidden, and no host outlives its window.
    fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        let _ = self.engine.detach_viewport();
        self.engine.stop();
        // Destroy from an idle: a destroy inside the close signal of the same
        // window re-enters GTK.
        let window = self.window.clone();
        gtk4::glib::idle_add_local_once(move || window.destroy());
    }

    /// Sends one key to the document. Returns `true` when it was sent.
    fn forward_key(
        &self,
        phase: KeyState,
        key: gtk4::gdk::Key,
        state: gtk4::gdk::ModifierType,
    ) -> bool {
        let stroke = input::map(key);
        // A release goes out only for a key that went down, so the document
        // never sees a stuck key.
        let repeat = if phase == KeyState::Up {
            if !self.pressed.borrow_mut().release(&stroke) {
                return false;
            }
            false
        } else {
            self.pressed.borrow_mut().press(&stroke)
        };
        if stroke.code == "AltRight" && stroke.key == "AltGraph" {
            self.alt_graph.set(phase == KeyState::Down);
        }
        let text = input::page_text(&stroke, state);
        match self.engine.send_key(
            self.surface_id,
            phase,
            &stroke.key,
            &stroke.code,
            input::modifier_bits(state, self.alt_graph.get()),
            repeat,
            text,
        ) {
            Ok(()) => true,
            Err(error) => {
                // The host is gone: never swallow a key for a dead document.
                tracing::debug!(%error, "cannot send a key to a document");
                self.pressed.borrow_mut().clear();
                false
            }
        }
    }
}

fn bad(message: &str) -> Value {
    serde_json::json!({ "message": message })
}

/// One point of the window in the coordinates of the document, in device
/// pixels. `None` outside the document.
fn document_point(
    area: &gtk4::DrawingArea,
    window: &gtk4::Window,
    x: f64,
    y: f64,
) -> Option<(f64, f64)> {
    let origin = area.compute_bounds(window)?;
    let scale = window.scale_factor() as f64;
    let x = (x - f64::from(origin.x())) * scale;
    let y = (y - f64::from(origin.y())) * scale;
    if x < 0.0 || y < 0.0 {
        return None;
    }
    Some((x, y))
}

/// The rectangle the document's engine must cover, in device pixels.
///
/// The size comes from the widget, not from the window request: a window that
/// has just been mapped still reports its old size, and a page that started at
/// 200 x 200 stayed a white square in the corner.
fn document_viewport(document: &Document) -> Option<ViewportRequest> {
    let surface = document
        .window
        .surface()?
        .downcast::<gdk4_x11::X11Surface>()
        .ok()?;
    // Before the window is drawn its allocation is one pixel: the requested
    // size is the honest answer then, and the next event carries the real one.
    let width = if document.area.allocated_width() >= 64 {
        document.area.allocated_width()
    } else {
        document.default_size.0
    };
    let height = if document.area.allocated_height() >= 64 {
        document.area.allocated_height()
    } else {
        document.default_size.1
    };
    let scale = document.window.scale_factor() as f32;
    Some(ViewportRequest {
        parent_xid: u64::from(surface.xid()),
        x: 0,
        y: 0,
        width: (width as f32 * scale).round() as u32,
        height: (height as f32 * scale).round() as u32,
        scale,
        background: 0x1e1e24,
    })
}

/// The files a document may load from its own extension: everything in the
/// folder, bounded, so one document cannot fill the engine's asset table.
fn extension_files(directory: &std::path::Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![directory.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if stack.len() < 64 {
                    stack.push(path);
                }
                continue;
            }
            if let Ok(relative) = path.strip_prefix(directory) {
                files.push(relative.to_string_lossy().replace('\\', "/"));
            }
            if files.len() >= 256 {
                return files;
            }
        }
    }
    files.sort();
    files
}

/// A line for the host log when a document cannot start.
fn device_log(message: &str) {
    tracing::warn!(%message, "extension document");
}
