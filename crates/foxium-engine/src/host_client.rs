//! The application side of the engine host.
//!
//! One [`EngineSlot`] owns at most one host process. It never spawns a second
//! host while the old one is alive: `stop` kills the process group, waits for
//! the exit status, and only then does `restart` spawn again.
//!
//! The slot has no GTK dependency. Thread events go through a callback; the
//! app turns that into a main-loop call. The lifecycle tests use the same path.

use std::collections::HashMap;
use std::io::BufRead;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::protocol::{
    self, Body, EventBody, FrameError, GeoPosition, ImeKind, Incoming, KeyState, LoadState,
    NavAction, OkBody,
};

/// The directory with the patched GStreamer MSE library and plugin.
///
/// GStreamer 1.24.2 cannot play YouTube's media source streams without the
/// patch: its source buffer quota is too small and its ready state transition
/// is late. `vendor/gst-mse-patch/build.sh` builds it. The environment
/// variable, then a directory next to the app, then the source tree are tried.
fn gst_mse_patch_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(directory) = std::env::var_os("FOXIUM_GST_MSE_DIR") {
        candidates.push(PathBuf::from(directory));
    }
    if let Ok(app) = std::env::current_exe() &&
        let Some(parent) = app.parent()
    {
        candidates.push(parent.join("gst-mse"));
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vendor/gst-mse-patch/out"),
    );
    candidates
        .into_iter()
        .find(|directory| directory.join("libgstmse.so").is_file())
}

/// Puts `directory` in front of the named path list variable.
fn prepend_to_path_list(directory: &PathBuf, variable: &str) -> std::ffi::OsString {
    let mut value = directory.clone().into_os_string();
    if let Some(existing) = std::env::var_os(variable) {
        value.push(":");
        value.push(existing);
    }
    value
}

/// The number of times one distinct host line is printed. A loop in the host
/// repeats one message; after this many copies it is silent.
const STDERR_REPEAT_LIMIT: u32 = 3;
/// How many distinct lines the filter remembers. The host writes many
/// distinct lines on a busy page (network, rendering), so this is generous;
/// it is only a memory bound, not a filter.
const STDERR_TRACK_LIMIT: usize = 4096;
/// At most this many lines pass per second. Distinct lines that repeat no
/// message can still flood, so the rate is capped.
const STDERR_LINES_PER_SECOND: u32 = 400;
/// One host line longer than this is cut.
const STDERR_LINE_LIMIT: usize = 2000;

/// Bounds the host's error output. Each distinct line is printed
/// [`STDERR_REPEAT_LIMIT`] times, and at most
/// [`STDERR_LINES_PER_SECOND`] lines pass per second. A dropped line is
/// counted and reported once per second. This is what keeps a repeating GLib
/// critical from writing gigabytes: one did, 3.9 GB, before this existed.
struct StderrFilter {
    seen: HashMap<String, u32>,
    window: Instant,
    in_window: u32,
    dropped: u64,
}

impl Default for StderrFilter {
    fn default() -> Self {
        Self {
            seen: HashMap::new(),
            window: Instant::now(),
            in_window: 0,
            dropped: 0,
        }
    }
}

impl StderrFilter {
    fn accept(&mut self, line: &str) -> Option<String> {
        let now = Instant::now();
        if now.duration_since(self.window) >= Duration::from_secs(1) {
            self.window = now;
            self.in_window = 0;
            if self.dropped > 0 {
                let dropped = std::mem::take(&mut self.dropped);
                return Some(format!("{dropped} host lines dropped in the last second"));
            }
        }

        let mut text = line.trim_end().to_string();
        if text.len() > STDERR_LINE_LIMIT {
            text.truncate(STDERR_LINE_LIMIT);
            text.push_str(" …");
        }

        match self.seen.get_mut(&text) {
            Some(count) => {
                *count += 1;
                // A repeated message is not printed again: this is the loop
                // case, and three copies say everything there is to say.
                if *count > STDERR_REPEAT_LIMIT {
                    return None;
                }
            }
            None => {
                if self.seen.len() < STDERR_TRACK_LIMIT {
                    self.seen.insert(text.clone(), 1);
                }
            }
        }

        if self.in_window >= STDERR_LINES_PER_SECOND {
            self.dropped += 1;
            return None;
        }
        self.in_window += 1;
        Some(text)
    }
}

/// How long the host may take to connect after it is spawned.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a clean stop may take before `SIGKILL`.
pub const STOP_TIMEOUT: Duration = Duration::from_millis(1_000);

/// Lifecycle state of the engine host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostState {
    Stopped,
    Starting,
    Handshaking,
    Attached,
    Crashed(String),
    Stopping,
}

impl HostState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Handshaking => "handshaking",
            Self::Attached => "attached",
            Self::Crashed(_) => "crashed",
            Self::Stopping => "stopping",
        }
    }

    pub fn is_attached(&self) -> bool {
        matches!(self, Self::Attached)
    }
}

/// What the slot tells the application.
///
/// `pid` is the host the event belongs to, so an event from a host that was
/// already stopped can never change the state of its replacement.
#[derive(Debug, Clone)]
pub enum SlotEvent {
    Ready {
        pid: i32,
        viewport_id: u32,
        width: u32,
        height: u32,
        scale: f32,
    },
    PageFocus(bool),
    HostLog {
        level: String,
        message: String,
    },
    Exited {
        pid: i32,
        reason: String,
    },
    /// The page changed its URL; the address bar follows this.
    UrlChanged {
        tab_id: u64,
        url: String,
    },
    TitleChanged {
        tab_id: u64,
        title: Option<String>,
    },
    LoadStatus {
        tab_id: u64,
        status: LoadState,
    },
    FirstFrame {
        tab_id: u64,
    },
    History {
        tab_id: u64,
        can_go_back: bool,
        can_go_forward: bool,
    },
    /// G5: a script the app ran in a page failed.
    ScriptError {
        tab_id: u64,
        tag: String,
        message: String,
    },
    /// G5.4: the text an `inspect` script evaluated to.
    Inspect {
        tab_id: u64,
        tag: String,
        json: String,
    },
    /// G5.3: a console message or an uncaught script error of a page.
    Console {
        tab_id: u64,
        level: String,
        message: String,
    },
    /// G5.4: the HTML of a page, for the Elements view.
    Html { tab_id: u64, html: String },
    /// G6: one web request the page started, for the Network view.
    /// G8.6: what Servo's network stack saw for one load.
    Response {
        tab_id: u64,
        request_id: String,
        finished: bool,
        method: String,
        url: String,
        destination: String,
        main_frame: bool,
        redirects: u32,
        status: Option<u16>,
        status_text: String,
        url_list: Vec<String>,
        headers: Vec<(String, String)>,
        from_cache: bool,
        aborted: bool,
        error: Option<String>,
        redirect_url: Option<String>,
        at: u64,
    },
    Request {
        tab_id: u64,
        request_id: String,
        method: String,
        url: String,
        destination: String,
        main_frame: bool,
        redirect: bool,
        referrer: String,
        headers: Vec<(String, String)>,
        blocked: bool,
        at: u64,
    },
    /// G8.3: the page entered or left fullscreen.
    Fullscreen {
        tab_id: u64,
        is_fullscreen: bool,
    },
    /// G8.3: the page asks for a permission. The app answers with
    /// [`EngineSlot::permission_decision`].
    Permission {
        tab_id: u64,
        request_id: u64,
        origin: String,
        feature: String,
    },
    /// G8.4: the page wants the system clipboard text.
    ClipboardRead {
        tab_id: u64,
        request_id: u64,
        origin: String,
        user_paste: bool,
    },
    /// G8.4: the page wrote the system clipboard.
    ClipboardWrite { tab_id: u64, text: String },
    /// G8.4: the page cleared the system clipboard.
    ClipboardClear { tab_id: u64 },
    /// G8.5: the page showed a notification. Servo already checked the
    /// permission, so this only arrives for a page the user allowed.
    Notification {
        tab_id: u64,
        origin: String,
        title: String,
        body: String,
        tag: String,
    },
    /// G8.5: the page asked for one position. The app answers with
    /// [`EngineSlot::geolocation_answer`].
    GeolocationRequest {
        tab_id: u64,
        request_id: u64,
        origin: String,
        high_accuracy: bool,
    },
    /// G8.5: the page started a position watch. The app sends updates with
    /// [`EngineSlot::geolocation_update`] until the stop event.
    GeolocationWatchStart {
        tab_id: u64,
        watch_id: u64,
        origin: String,
        high_accuracy: bool,
    },
    /// G8.5: the page cleared a watch, or its document went away.
    GeolocationWatchStop { tab_id: u64, watch_id: u64 },
    PageCrashed {
        tab_id: u64,
        reason: String,
    },
}

/// Where the host window must go. Device pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportRequest {
    pub parent_xid: u64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub background: u32,
}

/// What went wrong while starting or writing.
#[derive(Debug)]
pub enum SlotError {
    /// A host is already running. Stop it first.
    Busy,
    Io(String),
    Protocol(String),
}

impl std::fmt::Display for SlotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(formatter, "an engine host is already running"),
            Self::Io(message) => write!(formatter, "io: {message}"),
            Self::Protocol(message) => write!(formatter, "protocol: {message}"),
        }
    }
}

impl std::error::Error for SlotError {}

type Notify = Arc<dyn Fn(SlotEvent) + Send + Sync>;

/// Owns one host process at most.
pub struct EngineSlot {
    host_path: PathBuf,
    extra_args: Vec<String>,
    /// The profile directory the host must use for Servo's own storage
    /// (cookies, site storage, caches). Without it the host falls back to a
    /// temporary directory shared by every profile.
    config_dir: Option<PathBuf>,
    notify: Notify,
    state: HostState,
    child: Option<Child>,
    pid: Option<i32>,
    /// Set by the handshake thread once the socket is connected.
    stream: Arc<Mutex<Option<Arc<Mutex<UnixStream>>>>>,
    reader: Option<thread::JoinHandle<()>>,
    next_id: u32,
}

impl EngineSlot {
    /// `host_path` is the `foxium-host` binary. `extra_args` exists for tests
    /// (`--headless`). `config_dir` is the profile's engine directory; `None`
    /// keeps the host's temporary fallback, which tests use.
    pub fn new(
        host_path: PathBuf,
        extra_args: Vec<String>,
        config_dir: Option<PathBuf>,
        notify: impl Fn(SlotEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            host_path,
            extra_args,
            config_dir,
            notify: Arc::new(notify),
            state: HostState::Stopped,
            child: None,
            pid: None,
            stream: Arc::new(Mutex::new(None)),
            reader: None,
            next_id: 1,
        }
    }

    pub fn state(&self) -> &HostState {
        &self.state
    }

    pub fn pid(&self) -> Option<i32> {
        self.pid
    }

    pub fn is_attached(&self) -> bool {
        self.state.is_attached()
    }

    /// Starts a host and attaches it to `viewport`.
    ///
    /// Returns `Busy` if a child exists. It never replaces a live child.
    pub fn start(&mut self, viewport: ViewportRequest) -> Result<(), SlotError> {
        if self.child.is_some() {
            return Err(SlotError::Busy);
        }

        let name = format!("foxium.{:032x}", random_u128());
        let token = format!("{:032x}", random_u128());

        let address = SocketAddr::from_abstract_name(name.as_bytes())
            .map_err(|error| SlotError::Io(error.to_string()))?;
        let listener = UnixListener::bind_addr(&address)
            .map_err(|error| SlotError::Io(format!("cannot listen on {name}: {error}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| SlotError::Io(error.to_string()))?;

        let mut command = Command::new(&self.host_path);
        command
            .arg("--socket")
            .arg(&name)
            .env("FOXIUM_HOST_TOKEN", &token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // The host writes GLib and GStreamer messages here. They go
            // through `StderrFilter`, because a repeating message must not
            // fill the disk: an endless GLib critical once wrote 3.9 GB.
            .stderr(Stdio::piped())
            // Its own process group, so a restart kills the whole tree.
            .process_group(0);
        if let Some(directory) = gst_mse_patch_dir() {
            // The patched MSE library and plugin come first on both paths, so
            // the engine loads them instead of the system copies. See
            // `vendor/gst-mse-patch/README.md` for why they are patched.
            command
                .env("LD_LIBRARY_PATH", prepend_to_path_list(&directory, "LD_LIBRARY_PATH"))
                .env("GST_PLUGIN_PATH", prepend_to_path_list(&directory, "GST_PLUGIN_PATH"));
        }
        for argument in &self.extra_args {
            command.arg(argument);
        }
        if let Some(directory) = &self.config_dir {
            command.env("FOXIUM_HOST_CONFIG_DIR", directory);
        }

        let mut child = command.spawn().map_err(|error| {
            SlotError::Io(format!(
                "cannot start {}: {error}",
                self.host_path.display()
            ))
        })?;

        let child_pid = child.id() as i32;
        self.pid = Some(child_pid);
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let reader = std::io::BufReader::new(stderr);
                let mut filter = StderrFilter::default();
                // Straight to the app's stderr, as an inherited stderr would
                // go, so the lines show up whatever the tracing filter is.
                for line in reader.lines().map_while(Result::ok) {
                    if let Some(message) = filter.accept(&line) {
                        eprintln!("{message}");
                    }
                }
            });
        }
        self.child = Some(child);
        self.set_state(HostState::Starting);

        let stream_slot = self.stream.clone();
        let notify = self.notify.clone();
        let token = token.clone();
        let viewport_id = 1;

        thread::spawn(move || {
            let stream = match accept_and_handshake(&listener, &token, child_pid, viewport_id) {
                Ok(stream) => stream,
                Err(reason) => {
                    notify(SlotEvent::Exited {
                        pid: child_pid,
                        reason,
                    });
                    return;
                }
            };

            let shared = Arc::new(Mutex::new(stream));
            *stream_slot.lock().expect("stream slot") = Some(shared.clone());

            let attach = Body::AttachViewport {
                viewport_id,
                parent_xid: viewport.parent_xid,
                x: viewport.x,
                y: viewport.y,
                width: viewport.width,
                height: viewport.height,
                scale: viewport.scale,
                background: viewport.background,
            };
            if let Err(error) = request_on(&shared, 1, &attach) {
                notify(SlotEvent::Exited {
                    pid: child_pid,
                    reason: format!("attach failed: {error}"),
                });
                return;
            }

            read_loop(shared, child_pid, notify);
        });

        Ok(())
    }

    /// Stops the host and reaps it. Safe to call when nothing runs.
    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            self.stream.lock().expect("stream slot").take();
            self.pid = None;
            self.set_state(HostState::Stopped);
            return;
        };

        self.set_state(HostState::Stopping);

        // Ask first, so the host can close its window and X connection.
        let pending = self.stream.lock().expect("stream slot").take();
        if let Some(shared) = pending {
            let id = self.next_id();
            let payload = protocol::request_payload(
                id,
                &Body::Shutdown {
                    reason: "app shutdown".into(),
                },
            );
            if let Ok(guard) = shared.lock() {
                let mut stream = &*guard;
                let _ = protocol::write_frame(&mut stream, &payload);
            }
            // The socket stays open for a moment, so the host reads the frame
            // instead of an EOF. The reader thread still holds a clone.
        }

        let pid = child.id() as i32;

        // It usually leaves on its own after `shutdown`; give it a moment so a
        // normal close is an exit and not a signal.
        let mut status = wait_with_timeout(&mut child, Duration::from_millis(300));

        // The whole group goes next, even when the host exited by itself: this
        // is what takes Servo's content processes down in G3. The host is
        // already gone in the clean case, so only the group is signalled.
        unsafe {
            libc::killpg(pid, libc::SIGTERM);
        }
        if status.is_none() {
            status = wait_with_timeout(&mut child, STOP_TIMEOUT);
        }

        let status = match status {
            Some(status) => Some(status),
            None => {
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                }
                child.wait().ok()
            }
        };

        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }

        self.pid = None;
        self.set_state(HostState::Stopped);
        tracing::info!(
            status = status.as_ref().map(describe_status).unwrap_or_default(),
            "engine host stopped"
        );
    }

    /// Stops the old host, waits for it, then starts a new one.
    pub fn restart(&mut self, viewport: ViewportRequest) -> Result<(), SlotError> {
        self.stop();
        self.start(viewport)
    }

    /// The app is going away.
    pub fn shutdown(&mut self) {
        self.stop();
    }

    /// Kills the host without a clean stop. Test and debug only.
    pub fn crash_for_test(&mut self) {
        if let Some(pid) = self.pid {
            tracing::warn!(pid, "killing the engine host for test");
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }

    /// Applies an event from the host side. Called on the main thread.
    pub fn on_event(&mut self, event: &SlotEvent) {
        match event {
            SlotEvent::Ready { pid, .. } => {
                // An event from a replaced host must not revive it.
                if self.pid == Some(*pid) {
                    self.set_state(HostState::Attached);
                }
            }
            // G8.4: the clipboard events only drive the app's own calls, so the
            // client itself has nothing to change.
            SlotEvent::ClipboardRead { .. }
            | SlotEvent::ClipboardWrite { .. }
            | SlotEvent::ClipboardClear { .. }
            | SlotEvent::Notification { .. }
            | SlotEvent::GeolocationRequest { .. }
            | SlotEvent::GeolocationWatchStart { .. }
            | SlotEvent::GeolocationWatchStop { .. }
            // G8.6: a response is for the app's Network view; the client itself
            // keeps no network state.
            | SlotEvent::Response { .. } => {}
            SlotEvent::Exited { pid, reason } => {
                if self.pid != Some(*pid) || matches!(self.state, HostState::Stopping | HostState::Stopped) {
                    return;
                }
                // Reap whatever is left, so no zombie stays. The socket can
                // close a moment before the process is gone, so a plain
                // `try_wait` is not enough: kill the group and wait for it.
                if let Some(mut child) = self.child.take() {
                    let pid = child.id() as i32;
                    if !matches!(child.try_wait(), Ok(Some(_))) {
                        unsafe {
                            libc::killpg(pid, libc::SIGKILL);
                        }
                        let _ = child.wait();
                    }
                }
                self.stream.lock().expect("stream slot").take();
                self.pid = None;
                self.set_state(HostState::Crashed(reason.clone()));
            }
            // Page events do not change the host lifecycle; the app handles
            // them itself.
            SlotEvent::PageFocus(_)
            | SlotEvent::HostLog { .. }
            | SlotEvent::UrlChanged { .. }
            | SlotEvent::TitleChanged { .. }
            | SlotEvent::LoadStatus { .. }
            | SlotEvent::FirstFrame { .. }
            | SlotEvent::History { .. }
            | SlotEvent::ScriptError { .. }
            | SlotEvent::Console { .. }
            | SlotEvent::Inspect { .. }
            | SlotEvent::Html { .. }
            | SlotEvent::Request { .. }
            | SlotEvent::Fullscreen { .. }
            | SlotEvent::Permission { .. }
            | SlotEvent::PageCrashed { .. } => {}
        }
    }

    pub fn send_key(
        &mut self,
        tab_id: u64,
        state: KeyState,
        key: &str,
        code: &str,
        modifiers: u32,
        repeat: bool,
        text: Option<String>,
    ) -> Result<(), SlotError> {
        let body = Body::InputKey {
            tab_id,
            state,
            key: key.to_string(),
            code: code.to_string(),
            modifiers,
            repeat,
            text,
        };
        self.request(&body).map(|_| ())
    }

    pub fn send_page_focus(&mut self, tab_id: u64, focused: bool) -> Result<(), SlotError> {
        self.request(&Body::PageFocus { tab_id, focused }).map(|_| ())
    }

    /// Takes the host window out of the parent and back to the X root.
    ///
    /// The app calls this before it destroys a GTK window that holds the host's
    /// child: a foreign child with a GL surface inside a surface that dies is
    /// what makes GDK abort (`_gdk_surface_destroy_hierarchy`).
    pub fn detach_viewport(&mut self) -> Result<(), SlotError> {
        self.request(&Body::DetachViewport { viewport_id: 1 })
            .map(|_| ())
    }

    pub fn send_ime(
        &mut self,
        tab_id: u64,
        kind: ImeKind,
        text: &str,
        cursor: i32,
    ) -> Result<(), SlotError> {
        let body = Body::InputIme {
            tab_id,
            kind,
            text: text.to_string(),
            cursor,
        };
        self.request(&body).map(|_| ())
    }

    /// Asks the host for a real page in `tab_id`, starting at `url` (or a
    /// blank page when it is `None`).
    pub fn create_tab(&mut self, tab_id: u64, url: Option<&str>) -> Result<(), SlotError> {
        self.request(&Body::CreateTab {
            tab_id,
            url: url.map(str::to_string),
        })
        .map(|_| ())
    }

    pub fn close_tab(&mut self, tab_id: u64) -> Result<(), SlotError> {
        self.request(&Body::CloseTab { tab_id }).map(|_| ())
    }

    pub fn activate_tab(&mut self, tab_id: u64) -> Result<(), SlotError> {
        self.request(&Body::ActivateTab { tab_id }).map(|_| ())
    }

    /// Sets the page zoom of one tab. 1.0 is 100 %.
    /// Runs `script` in one tab's page (G5 content scripts, bridge answers).
    pub fn evaluate(&mut self, tab_id: u64, script: &str, tag: &str) -> Result<(), SlotError> {
        self.evaluate_in_world(tab_id, script, tag, None)
    }

    /// G8 M11: runs `script` in the isolated world `world` of the tab's page.
    /// A `None` world is the page's own world.
    pub fn evaluate_in_world(
        &mut self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
    ) -> Result<(), SlotError> {
        self.request(&Body::Evaluate {
            tab_id,
            script: script.to_string(),
            tag: tag.to_string(),
            world: world.map(str::to_string),
        })
        .map(|_| ())
    }

    pub fn set_zoom(&mut self, tab_id: u64, zoom: f32) -> Result<(), SlotError> {
        self.request(&Body::SetZoom { tab_id, zoom }).map(|_| ())
    }

    /// Mutes or unmutes one tab's media inside Foxium.
    pub fn set_muted(&mut self, tab_id: u64, muted: bool) -> Result<(), SlotError> {
        self.request(&Body::SetMuted { tab_id, muted }).map(|_| ())
    }

    /// Mutes or unmutes all media instances in the host process.
    pub fn set_all_muted(&mut self, muted: bool) -> Result<(), SlotError> {
        self.request(&Body::SetAllMuted { muted }).map(|_| ())
    }

    /// Remembers a muted website origin in the media backend.
    pub fn set_site_muted(&mut self, site: &str, muted: bool) -> Result<(), SlotError> {
        self.request(&Body::SetSiteMuted {
            site: site.to_string(),
            muted,
        })
        .map(|_| ())
    }

    /// Asks for the page's HTML (G5.4 Elements view). The answer is
    /// `SlotEvent::Html`.
    pub fn page_html(&mut self, tab_id: u64) -> Result<(), SlotError> {
        self.request(&Body::PageHtml { tab_id }).map(|_| ())
    }

    /// Runs `script` in the page and asks for the text it evaluates to. The
    /// answer is `SlotEvent::Inspect` with the same `tag` (G5.4).
    pub fn inspect(&mut self, tab_id: u64, script: &str, tag: &str) -> Result<(), SlotError> {
        self.inspect_frames(tab_id, script, tag, None, false, &[])
    }

    /// G8 M13: runs `script` in an isolated world, or in selected frames,
    /// and asks for a JSON array with one entry per targeted frame.
    pub fn inspect_frames(
        &mut self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
        all_frames: bool,
        frame_ids: &[u64],
    ) -> Result<(), SlotError> {
        self.request(&Body::Inspect {
            tab_id,
            script: script.to_string(),
            tag: tag.to_string(),
            world: world.map(str::to_string),
            all_frames,
            frame_ids: frame_ids.to_vec(),
        })
        .map(|_| ())
    }

    /// Asks the host to present the page once more, without a resize (G5.5).
    pub fn repaint(&mut self, tab_id: u64) -> Result<(), SlotError> {
        self.request(&Body::Repaint { tab_id }).map(|_| ())
    }

    /// G5.6: lets the page of `tab_id` load `files` of `directory` under
    /// `token`. The host answers those URLs itself, so the page never needs a
    /// private scheme that the engine cannot load.
    pub fn register_assets(
        &mut self,
        tab_id: u64,
        token: &str,
        directory: &str,
        files: &[String],
    ) -> Result<(), SlotError> {
        self.request(&Body::Assets {
            tab_id,
            token: token.to_string(),
            directory: directory.to_string(),
            files: files.to_vec(),
        })
        .map(|_| ())
    }

    /// G7: the script that runs before the scripts of the tab's document.
    pub fn set_start_script(&mut self, tab_id: u64, script: &str) -> Result<(), SlotError> {
        self.request(&Body::StartScript {
            tab_id,
            script: script.to_string(),
        })
        .map(|_| ())
    }

    /// G6: turns the engine's request report on or off. While it is off, the
    /// engine sends no request event at all.
    pub fn watch_network(&mut self, on: bool) -> Result<(), SlotError> {
        self.request(&Body::WatchNetwork { on }).map(|_| ())
    }

    /// G6: the address patterns the Network view blocks. A matching load is
    /// cancelled before the network; an empty list blocks nothing.
    pub fn set_blocks(&mut self, patterns: &[String]) -> Result<(), SlotError> {
        self.request(&Body::Block {
            patterns: patterns.to_vec(),
        })
        .map(|_| ())
    }

    pub fn navigate(&mut self, tab_id: u64, url: &str) -> Result<(), SlotError> {
        self.request(&Body::Navigate {
            tab_id,
            url: url.to_string(),
        })
        .map(|_| ())
    }

    pub fn navigation(&mut self, tab_id: u64, action: NavAction) -> Result<(), SlotError> {
        self.request(&Body::NavigationAction { tab_id, action })
            .map(|_| ())
    }

    /// G8.3: the user's answer to one permission prompt.
    pub fn permission_decision(
        &mut self,
        request_id: u64,
        allow: bool,
    ) -> Result<(), SlotError> {
        self.request(&Body::PermissionDecision {
            request_id,
            allow,
        })
        .map(|_| ())
    }

    /// G8.3: ends the page's fullscreen state through its own API.
    /// G8.4: the app's answer to a waiting clipboard read. `None` refuses it.
    pub fn clipboard_answer(
        &mut self,
        request_id: u64,
        text: Option<String>,
    ) -> Result<(), SlotError> {
        self.request(&Body::ClipboardAnswer { request_id, text })
            .map(|_| ())
    }

    /// G8.5: passes the app's answer to a waiting geolocation request.
    pub fn geolocation_answer(
        &mut self,
        request_id: u64,
        position: Option<GeoPosition>,
    ) -> Result<(), SlotError> {
        self.request(&Body::GeolocationAnswer {
            request_id,
            position,
        })
        .map(|_| ())
    }

    /// G8.5: one update for a running geolocation watch.
    pub fn geolocation_update(
        &mut self,
        watch_id: u64,
        position: Option<GeoPosition>,
    ) -> Result<(), SlotError> {
        self.request(&Body::GeolocationUpdate { watch_id, position })
            .map(|_| ())
    }

    pub fn exit_fullscreen(&mut self, tab_id: u64) -> Result<(), SlotError> {
        self.request(&Body::ExitFullscreen { tab_id }).map(|_| ())
    }

    /// Shows or hides the whole page surface (G4: the new-tab view).
    pub fn set_page_visible(&mut self, visible: bool) -> Result<(), SlotError> {
        self.request(&Body::SetPageVisible { visible }).map(|_| ())
    }

    /// Pointer moved over the page, in device pixels.
    pub fn pointer_move(&mut self, tab_id: u64, x: f64, y: f64) -> Result<(), SlotError> {
        self.request(&Body::PointerMove { tab_id, x, y }).map(|_| ())
    }

    pub fn pointer_button(
        &mut self,
        tab_id: u64,
        button: u32,
        pressed: bool,
        x: f64,
        y: f64,
    ) -> Result<(), SlotError> {
        self.request(&Body::PointerButton {
            tab_id,
            button,
            pressed,
            x,
            y,
        })
        .map(|_| ())
    }

    pub fn pointer_wheel(
        &mut self,
        tab_id: u64,
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        lines: bool,
    ) -> Result<(), SlotError> {
        self.request(&Body::PointerWheel {
            tab_id,
            x,
            y,
            delta_x,
            delta_y,
            lines,
        })
        .map(|_| ())
    }

    /// Sends a new rectangle. The caller must be attached.
    /// G8.3: puts the host window into a new parent.
    ///
    /// A window manager can give the GTK toplevel a new X window when the
    /// window changes state (fullscreen is the common case). The old parent is
    /// gone then, so a resize alone fails with an X error and the page goes
    /// black. The host must attach again, exactly as it does at startup.
    pub fn attach_viewport(&mut self, viewport: ViewportRequest) -> Result<(), SlotError> {
        self.request(&Body::AttachViewport {
            viewport_id: 1,
            parent_xid: viewport.parent_xid,
            x: viewport.x,
            y: viewport.y,
            width: viewport.width,
            height: viewport.height,
            scale: viewport.scale,
            background: viewport.background,
        })
        .map(|_| ())
    }

    pub fn set_viewport(&mut self, viewport: ViewportRequest) -> Result<(), SlotError> {
        self.request(&Body::SetViewport {
            viewport_id: 1,
            x: viewport.x,
            y: viewport.y,
            width: viewport.width,
            height: viewport.height,
            scale: viewport.scale,
            background: viewport.background,
        })
        .map(|_| ())
    }

    fn request(&mut self, body: &Body) -> Result<(), SlotError> {
        let shared = {
            let guard = self.stream.lock().expect("stream slot");
            guard.clone()
        };
        let Some(shared) = shared else {
            return Err(SlotError::Io("no connection".into()));
        };
        let id = self.next_id();
        request_on(&shared, id, body).map_err(|error| SlotError::Io(error))
    }

    fn next_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(2);
        id
    }

    fn set_state(&mut self, state: HostState) {
        self.state = state;
    }
}

/// Accepts one connection, checks the peer, performs the handshake and returns
/// the ready stream. Runs on its own thread.
fn accept_and_handshake(
    listener: &UnixListener,
    token: &str,
    expected_pid: i32,
    viewport_id: u32,
) -> Result<UnixStream, String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let stream = loop {
        match listener.accept() {
            Ok((stream, _address)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(format!("no host connected within {CONNECT_TIMEOUT:?}"));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(format!("accept failed: {error}")),
        }
    };

    let (uid, pid) = peer_credentials(&stream)?;
    let own_uid = unsafe { libc::geteuid() };
    if uid != own_uid {
        return Err(format!("peer uid {uid} is not {own_uid}"));
    }
    // The peer must be the child we spawned, not another process of this user.
    if pid != expected_pid {
        return Err(format!("peer pid {pid} is not the host {expected_pid}"));
    }

    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_millis(500)))
        .map_err(|error| error.to_string())?;

    let hello = Body::Hello {
        protocol: protocol::PROTOCOL_VERSION,
        min_protocol: protocol::PROTOCOL_VERSION,
        token: token.to_string(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    {
        let mut writer = &stream;
        protocol::write_frame(&mut writer, &protocol::request_payload(1, &hello))
            .map_err(|error| format!("cannot send hello: {error}"))?;
    }

    let payload = protocol::read_frame(&mut &stream)
        .map_err(|error| format!("no hello response: {error}"))?;
    match protocol::decode(&payload) {
        Ok(Incoming::Response {
            ok: Some(OkBody::Hello { protocol: version, pid, .. }),
            ..
        }) => {
            if version != protocol::PROTOCOL_VERSION {
                return Err(format!("host speaks protocol {version}"));
            }
            tracing::info!(host_pid = pid, viewport_id, "engine host greeted");
        }
        Ok(Incoming::Response { err: Some(error), .. }) => {
            return Err(format!("{}: {}", error.code, error.message));
        }
        Ok(_) => return Err("unexpected handshake frame".into()),
        Err(error) => return Err(format!("bad handshake: {error}")),
    }

    stream
        .set_read_timeout(None)
        .map_err(|error| error.to_string())?;

    Ok(stream)
}

/// Reads frames until the connection ends, then reports why.
fn read_loop(shared: Arc<Mutex<UnixStream>>, pid: i32, notify: Notify) {
    let mut stream = match shared.lock().expect("stream").try_clone() {
        Ok(stream) => stream,
        Err(error) => {
            notify(SlotEvent::Exited {
                pid,
                reason: format!("cannot clone the socket: {error}"),
            });
            return;
        }
    };

    loop {
        match protocol::read_frame(&mut stream) {
            Ok(payload) => match protocol::decode(&payload) {
                Ok(Incoming::Event { body, .. }) => match body {
                    EventBody::ViewportReady {
                        viewport_id,
                        width,
                        height,
                        scale,
                    } => notify(SlotEvent::Ready {
                        pid,
                        viewport_id,
                        width,
                        height,
                        scale,
                    }),
                    EventBody::ViewportLost { reason, .. } => notify(SlotEvent::Exited {
                        pid,
                        reason: format!("viewport lost: {reason}"),
                    }),
                    EventBody::PageFocusChanged { focused, .. } => {
                        notify(SlotEvent::PageFocus(focused))
                    }
                    EventBody::UrlChanged { tab_id, url } => {
                        notify(SlotEvent::UrlChanged { tab_id, url })
                    }
                    EventBody::TitleChanged { tab_id, title } => {
                        notify(SlotEvent::TitleChanged { tab_id, title })
                    }
                    EventBody::LoadStatus { tab_id, status } => {
                        notify(SlotEvent::LoadStatus { tab_id, status })
                    }
                    EventBody::FirstFrame { tab_id } => notify(SlotEvent::FirstFrame { tab_id }),
                    EventBody::Fullscreen {
                        tab_id,
                        is_fullscreen,
                    } => notify(SlotEvent::Fullscreen {
                        tab_id,
                        is_fullscreen,
                    }),
                    EventBody::Permission {
                        tab_id,
                        request_id,
                        origin,
                        feature,
                    } => notify(SlotEvent::Permission {
                        tab_id,
                        request_id,
                        origin,
                        feature,
                    }),
                    EventBody::ClipboardRead {
                        tab_id,
                        request_id,
                        origin,
                        user_paste,
                    } => notify(SlotEvent::ClipboardRead {
                        tab_id,
                        request_id,
                        origin,
                        user_paste,
                    }),
                    EventBody::Notification {
                        tab_id,
                        origin,
                        title,
                        body,
                        tag,
                    } => notify(SlotEvent::Notification {
                        tab_id,
                        origin,
                        title,
                        body,
                        tag,
                    }),
                    EventBody::GeolocationRequest {
                        tab_id,
                        request_id,
                        origin,
                        high_accuracy,
                    } => notify(SlotEvent::GeolocationRequest {
                        tab_id,
                        request_id,
                        origin,
                        high_accuracy,
                    }),
                    EventBody::GeolocationWatchStart {
                        tab_id,
                        watch_id,
                        origin,
                        high_accuracy,
                    } => notify(SlotEvent::GeolocationWatchStart {
                        tab_id,
                        watch_id,
                        origin,
                        high_accuracy,
                    }),
                    EventBody::GeolocationWatchStop { tab_id, watch_id } => {
                        notify(SlotEvent::GeolocationWatchStop { tab_id, watch_id })
                    }
                    EventBody::ClipboardWrite { tab_id, text } => {
                        notify(SlotEvent::ClipboardWrite { tab_id, text })
                    }
                    EventBody::ClipboardClear { tab_id } => {
                        notify(SlotEvent::ClipboardClear { tab_id })
                    }
                    EventBody::HistoryChanged {
                        tab_id,
                        can_go_back,
                        can_go_forward,
                    } => notify(SlotEvent::History {
                        tab_id,
                        can_go_back,
                        can_go_forward,
                    }),
                    EventBody::ScriptError {
                        tab_id,
                        tag,
                        message,
                    } => notify(SlotEvent::ScriptError {
                        tab_id,
                        tag,
                        message,
                    }),
                    EventBody::Console {
                        tab_id,
                        level,
                        message,
                    } => notify(SlotEvent::Console {
                        tab_id,
                        level,
                        message,
                    }),
                    EventBody::Inspect { tab_id, tag, json } => {
                        notify(SlotEvent::Inspect { tab_id, tag, json })
                    }
                    EventBody::Html { tab_id, html } => {
                        notify(SlotEvent::Html { tab_id, html })
                    }
                    EventBody::NetworkResponse {
                        tab_id,
                        request_id,
                        finished,
                        method,
                        url,
                        destination,
                        main_frame,
                        redirects,
                        status,
                        status_text,
                        url_list,
                        headers,
                        from_cache,
                        aborted,
                        error,
                        redirect_url,
                        at,
                    } => notify(SlotEvent::Response {
                        tab_id,
                        request_id,
                        finished,
                        method,
                        url,
                        destination,
                        main_frame,
                        redirects,
                        status,
                        status_text,
                        url_list,
                        headers,
                        from_cache,
                        aborted,
                        error,
                        redirect_url,
                        at,
                    }),
                    EventBody::Request {
                        tab_id,
                        request_id,
                        method,
                        url,
                        destination,
                        main_frame,
                        redirect,
                        referrer,
                        headers,
                        blocked,
                        at,
                    } => notify(SlotEvent::Request {
                        tab_id,
                        request_id,
                        method,
                        url,
                        destination,
                        main_frame,
                        redirect,
                        referrer,
                        headers,
                        blocked,
                        at,
                    }),
                    EventBody::PageCrashed { tab_id, reason } => {
                        notify(SlotEvent::PageCrashed { tab_id, reason })
                    }
                    EventBody::Log { level, message } => {
                        notify(SlotEvent::HostLog { level, message })
                    }
                },
                Ok(Incoming::Response { err: Some(error), .. }) => {
                    notify(SlotEvent::HostLog {
                        level: "warn".into(),
                        message: format!("request failed: {} {}", error.code, error.message),
                    });
                }
                Ok(_) => {}
                Err(error) => {
                    notify(SlotEvent::HostLog {
                        level: "warn".into(),
                        message: format!("bad frame from the host: {error}"),
                    });
                }
            },
            Err(FrameError::Closed) => {
                notify(SlotEvent::Exited {
                    pid,
                    reason: "the host closed the connection".into(),
                });
                return;
            }
            Err(error) => {
                notify(SlotEvent::Exited {
                    pid,
                    reason: error.to_string(),
                });
                return;
            }
        }
    }
}

fn request_on(shared: &Arc<Mutex<UnixStream>>, id: u32, body: &Body) -> Result<(), String> {
    let payload = protocol::request_payload(id, body);
    let guard = shared.lock().map_err(|_| "socket lock".to_string())?;
    protocol::write_frame(&mut &*guard, &payload).map_err(|error| error.to_string())
}

fn peer_credentials(stream: &UnixStream) -> Result<(u32, i32), String> {
    use std::os::unix::io::AsRawFd;

    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credentials as *mut _ as *mut libc::c_void,
            &mut length,
        )
    };
    if result != 0 {
        return Err("cannot read peer credentials".into());
    }
    Ok((credentials.uid, credentials.pid))
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn random_u128() -> u128 {
    use std::io::Read;

    let mut bytes = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        if file.read_exact(&mut bytes).is_ok() {
            return u128::from_ne_bytes(bytes);
        }
    }
    // Fallback: still unique enough for a socket name. Not a secret.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    nanos ^ (u128::from(std::process::id()) << 64) ^ 0x9E37_79B9_7F4A_7C15
}

/// Exit status of a host, for logs and tests.
pub fn describe_status(status: &ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        _ => "unknown status".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_names_differ() {
        assert_ne!(random_u128(), random_u128());
    }

    #[test]
    fn stderr_repeats_are_bounded() {
        let mut filter = StderrFilter::default();
        for _ in 0..STDERR_REPEAT_LIMIT {
            assert_eq!(filter.accept("same line"), Some("same line".into()));
        }
        // The next copies of a message are silent, however many arrive.
        assert_eq!(filter.accept("same line"), None);
        assert_eq!(filter.accept("same line"), None);
        assert_eq!(filter.accept("other"), Some("other".into()));
    }

    #[test]
    fn stderr_rate_is_bounded() {
        let mut filter = StderrFilter::default();
        let mut passed = 0;
        for index in 0..(STDERR_LINES_PER_SECOND * 2) {
            if filter.accept(&format!("line {index}")).is_some() {
                passed += 1;
            }
        }
        assert!(passed <= STDERR_LINES_PER_SECOND, "{passed} lines passed");
        // Distinct lines are not forgotten: a known one still passes once
        // the window has moved on.
        filter.window = Instant::now() - Duration::from_secs(2);
        let line = filter.accept("line 0");
        assert!(line.is_some(), "a known line must still pass");
        let text = line.unwrap();
        assert!(text.contains("dropped"), "the summary is reported: {text}");
    }

    #[test]
    fn state_labels_are_stable() {
        assert_eq!(HostState::Attached.label(), "attached");
        assert!(HostState::Attached.is_attached());
        assert!(!HostState::Crashed("x".into()).is_attached());
        assert_eq!(
            HostState::Crashed("x".into()).label(),
            "crashed"
        );
    }
}
