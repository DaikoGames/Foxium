//! The engine host process.
//!
//! ```text
//! foxium-host --socket foxium.<32 hex> [--headless]
//! ```
//!
//! The application owns the abstract socket and listens. The host connects,
//! sends nothing first, and answers the app's `hello` with a version, its pid
//! and its limits. Every frame after that is a request from the app or an
//! event from the host. Nothing is trusted: `protocol::decode` validates the
//! version, the type, every field cap and every range before a body is used.
//!
//! Two modes:
//!
//! - windowed (default): a winit window reparented into the GTK toplevel.
//! - `--headless`: no X, no window. Protocol and lifecycle tests use it.
//!
//! Lifecycle: the host dies with the app (`PR_SET_PDEATHSIG`), is killed with
//! its process group on restart, and leaves when the socket closes, when the
//! app sends `shutdown`, or when its window is closed.

use std::env;
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowId};

use crate::protocol::{
    self, Body, ErrorBody, EventBody, FrameError, GeoPosition, Incoming, Limits, LoadState,
    NavAction, OkBody, code,
};

pub mod network;
pub mod page;
pub mod window;

/// How long the host retries the connect before it gives up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the host waits for the app's `hello` after connecting.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Exit codes, documented in `M2_INPUT_AND_HOST.md`.
pub mod exit {
    pub const OK: i32 = 0;
    pub const USAGE: i32 = 2;
    pub const PROTOCOL: i32 = 3;
    pub const WINDOW: i32 = 4;
    pub const IO: i32 = 5;
}

/// Command line of the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// Abstract socket name, without the leading NUL.
    pub socket: String,
    /// No window, no X11. For tests.
    pub headless: bool,
}

impl Args {
    pub fn parse(arguments: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut socket = None;
        let mut headless = false;
        let mut arguments = arguments.peekable();
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--socket" => {
                    let value = arguments.next().ok_or("--socket needs a name")?;
                    socket = Some(value);
                }
                "--headless" => headless = true,
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let socket = socket.ok_or("--socket is required")?;
        if socket.is_empty() || socket.len() > 100 || socket.as_bytes().contains(&0) {
            return Err("socket name is not usable".into());
        }
        Ok(Self { socket, headless })
    }
}

/// A validated viewport request, ready for the window layer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Geometry {
    parent_xid: u64,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f32,
    background: u32,
}

/// What the request handler may do to a viewport and its pages. Headless keeps
/// the tab bookkeeping but has no engine.
trait ViewportOps {
    fn attach(&mut self, geometry: &Geometry) -> Result<(), String>;
    fn resize(&mut self, geometry: &Geometry) -> Result<(), String>;
    fn detach(&mut self) -> Result<(), String>;
    /// Maps or unmaps the whole page surface (G4 new-tab view).
    fn set_page_visible(&mut self, visible: bool) -> Result<(), String>;
    fn create_tab(&mut self, tab_id: u64, url: Option<&str>) -> Result<(), String>;
    fn close_tab(&mut self, tab_id: u64) -> Result<(), String>;
    fn activate_tab(&mut self, tab_id: u64) -> Result<(), String>;
    fn set_zoom(&mut self, tab_id: u64, zoom: f32) -> Result<(), String>;
    fn set_muted(&mut self, tab_id: u64, muted: bool) -> Result<(), String>;
    fn set_all_muted(&mut self, muted: bool) -> Result<(), String>;
    fn set_site_muted(&mut self, site: &str, muted: bool) -> Result<(), String>;
    fn evaluate(
        &mut self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
    ) -> Result<(), String>;
    fn page_html(&mut self, tab_id: u64) -> Result<(), String>;
    fn inspect(
        &mut self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
        all_frames: bool,
        frame_ids: &[u64],
    ) -> Result<(), String>;
    fn register_assets(
        &mut self,
        tab_id: u64,
        token: &str,
        directory: &str,
        files: &[String],
    ) -> Result<(), String>;
    /// G7: the script that runs before the scripts of the tab's document.
    fn set_start_script(&mut self, tab_id: u64, script: &str) -> Result<(), String>;
    fn watch_network(&mut self, on: bool) -> Result<(), String>;
    fn set_blocks(&mut self, patterns: &[String]) -> Result<(), String>;
    /// G8.3: passes the user's answer back to the waiting page.
    fn permission_decision(&mut self, request_id: u64, allow: bool) -> Result<(), String>;
    /// G8.3: ends the page's fullscreen state through the page's own API.
    fn exit_fullscreen(&mut self, tab_id: u64) -> Result<(), String>;
    /// G8.4: passes the app's answer to a waiting clipboard read.
    fn clipboard_answer(&mut self, request_id: u64, text: Option<String>) -> Result<(), String>;
    /// G8.5: passes the app's answer to a waiting geolocation request.
    fn geolocation_answer(
        &mut self,
        request_id: u64,
        position: Option<GeoPosition>,
    ) -> Result<(), String>;
    /// G8.5: one update for a running geolocation watch.
    fn geolocation_update(
        &mut self,
        watch_id: u64,
        position: Option<GeoPosition>,
    ) -> Result<(), String>;
    fn repaint(&mut self, tab_id: u64) -> Result<(), String>;
    fn navigate(&mut self, tab_id: u64, url: &str) -> Result<(), String>;
    fn action(&mut self, tab_id: u64, action: NavAction) -> Result<(), String>;
    fn input_key(
        &mut self,
        tab_id: u64,
        down: bool,
        key: &str,
        code: &str,
        modifiers: u32,
        repeat: bool,
        text: Option<&str>,
    ) -> Result<(), String>;
    fn page_focus(&mut self, tab_id: u64, focused: bool) -> Result<(), String>;
    fn pointer_move(&mut self, tab_id: u64, x: f32, y: f32) -> Result<(), String>;
    fn pointer_button(
        &mut self,
        tab_id: u64,
        button: u32,
        pressed: bool,
        x: f32,
        y: f32,
    ) -> Result<(), String>;
    fn pointer_wheel(
        &mut self,
        tab_id: u64,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
        lines: bool,
    ) -> Result<(), String>;
}

/// The most characters of one page's HTML that cross to the app. A larger
/// page is cut; the Elements view says so.
const MAX_HTML_CHARS: usize = 1_000_000;

/// The most characters of one inspect answer (a DOM tree or a node's styles).
const MAX_INSPECT_CHARS: usize = 400_000;

/// A page event that crossed from Servo to the winit loop.
#[derive(Debug, Clone)]
pub enum PageEvent {
    FrameReady { tab_id: u64 },
    /// The page has work that needs the loop to run again soon: a playing
    /// video, an animation, a scrolling marquee. Without this the host loop
    /// sleeps and the page freezes on its first frame.
    Animating { tab_id: u64, animating: bool },
    Url { tab_id: u64, url: String },
    Title { tab_id: u64, title: Option<String> },
    Load { tab_id: u64, status: LoadState },
    History { tab_id: u64, can_go_back: bool, can_go_forward: bool },
    Crashed { tab_id: u64, reason: String },
    /// G5: a script that the app ran in a page failed.
    ScriptError {
        tab_id: u64,
        tag: String,
        message: String,
    },
    /// G5.4: the text an `inspect` script evaluated to.
    Inspect { tab_id: u64, tag: String, json: String },
    /// G5.3: a console message or an uncaught script error of a page.
    Console {
        tab_id: u64,
        level: String,
        message: String,
    },
    /// G5.4: the HTML of a page, for the Elements view.
    Html { tab_id: u64, html: String },
    /// G8.3: the page entered or left fullscreen.
    Fullscreen { tab_id: u64, is_fullscreen: bool },
    /// G8.3: the page asks the browser for a permission.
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
    /// G8.5: the page asked for one position.
    GeolocationRequest {
        tab_id: u64,
        request_id: u64,
        origin: String,
        high_accuracy: bool,
    },
    /// G8.5: the page started a position watch.
    GeolocationWatchStart {
        tab_id: u64,
        watch_id: u64,
        origin: String,
        high_accuracy: bool,
    },
    /// G8.5: the page cleared a watch, or its document went away.
    GeolocationWatchStop { tab_id: u64, watch_id: u64 },
    /// G8.6: one response of the network stack, or its final state.
    /// G8 M7: `redirect_url` names the target of a redirect hop.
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
    /// G6: one web request the page started, for the Network view.
    /// G8 M7: it comes from the observer with the same request id as the
    /// response, not from a separate interception callback.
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
}

/// Whether the host keeps running after a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Exit,
}

/// State shared by both modes: what is attached and since when.
struct Core {
    attached: Option<Geometry>,
    started: Instant,
    /// Tab bookkeeping lives here, so headless and windowed hosts agree on
    /// which tabs exist even when no engine is running.
    tabs: Vec<u64>,
    active_tab: u64,
}

impl Core {
    fn new() -> Self {
        Self {
            attached: None,
            started: Instant::now(),
            tabs: Vec::new(),
            active_tab: 0,
        }
    }

    /// Applies one request. Never panics; every failure is an error body.
    fn handle(
        &mut self,
        id: u32,
        body: Body,
        ops: &mut dyn ViewportOps,
    ) -> (Result<OkBody, ErrorBody>, Flow) {
        match body {
            Body::Hello { .. } => (
                Err(ErrorBody::new(code::BUSY, "the host is already greeted")),
                Flow::Continue,
            ),
            Body::AttachViewport {
                viewport_id,
                parent_xid,
                x,
                y,
                width,
                height,
                scale,
                background,
            } => {
                let geometry = Geometry {
                    parent_xid,
                    x,
                    y,
                    width,
                    height,
                    scale,
                    background,
                };
                match ops.attach(&geometry) {
                    Ok(()) => {
                        self.attached = Some(geometry);
                        tracing::info!(
                            viewport_id,
                            parent_xid,
                            width,
                            height,
                            "viewport attached"
                        );
                        (
                            Ok(OkBody::AttachViewport {
                                viewport_id,
                                width,
                                height,
                                scale,
                            }),
                            Flow::Continue,
                        )
                    }
                    Err(message) => {
                        tracing::warn!(%message, "attach refused");
                        (
                            Err(ErrorBody::new(code::INVALID_ARGUMENT, message)),
                            Flow::Continue,
                        )
                    }
                }
            }
            Body::SetViewport {
                viewport_id,
                x,
                y,
                width,
                height,
                scale,
                background,
            } => {
                if self.attached.is_none() {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            "set_viewport before attach",
                        )),
                        Flow::Continue,
                    );
                }
                let geometry = Geometry {
                    parent_xid: self.attached.map(|g| g.parent_xid).unwrap_or(0),
                    x,
                    y,
                    width,
                    height,
                    scale,
                    background,
                };
                match ops.resize(&geometry) {
                    Ok(()) => {
                        self.attached = Some(geometry);
                        (
                            Ok(OkBody::SetViewport {
                                viewport_id,
                                width,
                                height,
                                scale,
                            }),
                            Flow::Continue,
                        )
                    }
                    Err(message) => {
                        tracing::warn!(%message, "resize refused");
                        (Err(ErrorBody::new(code::INTERNAL, message)), Flow::Continue)
                    }
                }
            }
            Body::PermissionDecision {
                request_id,
                allow,
            } => match ops.permission_decision(request_id, allow) {
                Ok(()) => (
                    Ok(OkBody::PermissionDecision { request_id }),
                    Flow::Continue,
                ),
                Err(message) => (
                    Err(ErrorBody::new(code::INVALID_ARGUMENT, message)),
                    Flow::Continue,
                ),
            },
            Body::ClipboardAnswer { request_id, text } => {
                match ops.clipboard_answer(request_id, text.clone()) {
                    Ok(()) => (
                        Ok(OkBody::ClipboardAnswer { request_id }),
                        Flow::Continue,
                    ),
                    Err(message) => (
                        Err(ErrorBody::new(code::INVALID_ARGUMENT, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::GeolocationAnswer { request_id, position } => {
                match ops.geolocation_answer(request_id, position) {
                    Ok(()) => (
                        Ok(OkBody::GeolocationAnswer { request_id }),
                        Flow::Continue,
                    ),
                    Err(message) => (
                        Err(ErrorBody::new(code::INVALID_ARGUMENT, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::GeolocationUpdate { watch_id, position } => {
                match ops.geolocation_update(watch_id, position) {
                    Ok(()) => (Ok(OkBody::GeolocationUpdate { watch_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::INVALID_ARGUMENT, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::ExitFullscreen { tab_id } => match ops.exit_fullscreen(tab_id) {
                Ok(()) => (Ok(OkBody::ExitFullscreen { tab_id }), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::INTERNAL, message)),
                    Flow::Continue,
                ),
            },
            Body::SetPageVisible { visible } => match ops.set_page_visible(visible) {
                Ok(()) => (Ok(OkBody::SetPageVisible { visible }), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::INTERNAL, message)),
                    Flow::Continue,
                ),
            },
            Body::DetachViewport { viewport_id } => {
                match ops.detach() {
                    Ok(()) => {
                        self.attached = None;
                        (
                            Ok(OkBody::DetachViewport { viewport_id }),
                            Flow::Continue,
                        )
                    }
                    Err(message) => (Err(ErrorBody::new(code::INTERNAL, message)), Flow::Continue),
                }
            }
            Body::InputKey {
                tab_id,
                state,
                key,
                code: key_code,
                modifiers,
                repeat,
                text,
            } => {
                let down = matches!(state, crate::protocol::KeyState::Down);
                match ops.input_key(
                    tab_id,
                    down,
                    &key,
                    &key_code,
                    modifiers,
                    repeat,
                    text.as_deref(),
                ) {
                    Ok(()) => (Ok(OkBody::InputKey), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::UNSUPPORTED, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::InputIme {
                tab_id,
                kind,
                text,
                cursor,
            } => {
                tracing::info!(tab_id, ?kind, bytes = text.len(), cursor, "ime");
                (Ok(OkBody::InputIme), Flow::Continue)
            }
            Body::PageFocus { tab_id, focused } => match ops.page_focus(tab_id, focused) {
                Ok(()) => (Ok(OkBody::PageFocus), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::UNSUPPORTED, message)),
                    Flow::Continue,
                ),
            },
            Body::CreateTab { tab_id, url } => match ops.create_tab(tab_id, url.as_deref()) {
                Ok(()) => {
                    if self.tabs.is_empty() {
                        self.active_tab = tab_id;
                    }
                    if !self.tabs.contains(&tab_id) {
                        self.tabs.push(tab_id);
                    }
                    (Ok(OkBody::CreateTab { tab_id }), Flow::Continue)
                }
                Err(message) => (
                    Err(ErrorBody::new(code::INTERNAL, message)),
                    Flow::Continue,
                ),
            },
            Body::CloseTab { tab_id } => match ops.close_tab(tab_id) {
                Ok(()) => {
                    self.tabs.retain(|id| *id != tab_id);
                    if self.active_tab == tab_id {
                        self.active_tab = self.tabs.first().copied().unwrap_or(0);
                    }
                    (Ok(OkBody::CloseTab { tab_id }), Flow::Continue)
                }
                Err(message) => (
                    Err(ErrorBody::new(code::INTERNAL, message)),
                    Flow::Continue,
                ),
            },
            Body::ActivateTab { tab_id } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.activate_tab(tab_id) {
                    Ok(()) => {
                        self.active_tab = tab_id;
                        (Ok(OkBody::ActivateTab { tab_id }), Flow::Continue)
                    }
                    Err(message) => (
                        Err(ErrorBody::new(code::INTERNAL, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::Evaluate {
                tab_id,
                script,
                tag,
                world,
            } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.evaluate(tab_id, &script, &tag, world.as_deref()) {
                    Ok(()) => (Ok(OkBody::Evaluate { tab_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::UNSUPPORTED, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::Assets {
                tab_id,
                token,
                directory,
                files,
            } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.register_assets(tab_id, &token, &directory, &files) {
                    Ok(()) => (Ok(OkBody::Assets { tab_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::UNSUPPORTED, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::StartScript { tab_id, script } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.set_start_script(tab_id, &script) {
                    Ok(()) => (Ok(OkBody::StartScript { tab_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::UNSUPPORTED, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::WatchNetwork { on } => match ops.watch_network(on) {
                Ok(()) => (Ok(OkBody::WatchNetwork { on }), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::UNSUPPORTED, message)),
                    Flow::Continue,
                ),
            },
            Body::Block { patterns } => match ops.set_blocks(&patterns) {
                Ok(()) => (Ok(OkBody::Block), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::UNSUPPORTED, message)),
                    Flow::Continue,
                ),
            },
            Body::Repaint { tab_id } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.repaint(tab_id) {
                    Ok(()) => (Ok(OkBody::Repaint { tab_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::UNSUPPORTED, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::Inspect {
                tab_id,
                script,
                tag,
                world,
                all_frames,
                frame_ids,
            } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.inspect(
                    tab_id,
                    &script,
                    &tag,
                    world.as_deref(),
                    all_frames,
                    &frame_ids,
                ) {
                    Ok(()) => (Ok(OkBody::Inspect { tab_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::UNSUPPORTED, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::PageHtml { tab_id } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.page_html(tab_id) {
                    Ok(()) => (Ok(OkBody::PageHtml { tab_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::UNSUPPORTED, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::SetZoom { tab_id, zoom } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.set_zoom(tab_id, zoom) {
                    Ok(()) => (Ok(OkBody::SetZoom { tab_id, zoom }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::INTERNAL, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::SetMuted { tab_id, muted } => {
                if !self.tabs.contains(&tab_id) {
                    return (
                        Err(ErrorBody::new(
                            code::INVALID_ARGUMENT,
                            format!("no tab {tab_id}"),
                        )),
                        Flow::Continue,
                    );
                }
                match ops.set_muted(tab_id, muted) {
                    Ok(()) => (Ok(OkBody::SetMuted { tab_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::INTERNAL, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::SetAllMuted { muted } => match ops.set_all_muted(muted) {
                Ok(()) => (Ok(OkBody::SetAllMuted { muted }), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::INTERNAL, message)),
                    Flow::Continue,
                ),
            },
            Body::SetSiteMuted { site, muted } => match ops.set_site_muted(&site, muted) {
                Ok(()) => (
                    Ok(OkBody::SetSiteMuted { site, muted }),
                    Flow::Continue,
                ),
                Err(message) => (
                    Err(ErrorBody::new(code::INTERNAL, message)),
                    Flow::Continue,
                ),
            },
            Body::Navigate { tab_id, url } => match ops.navigate(tab_id, &url) {
                Ok(()) => (Ok(OkBody::Navigate { tab_id }), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::INVALID_ARGUMENT, message)),
                    Flow::Continue,
                ),
            },
            Body::NavigationAction { tab_id, action } => match ops.action(tab_id, action) {
                Ok(()) => (Ok(OkBody::NavigationAction { tab_id }), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::INVALID_ARGUMENT, message)),
                    Flow::Continue,
                ),
            },
            Body::PointerMove { tab_id, x, y } => {
                match ops.pointer_move(tab_id, x as f32, y as f32) {
                    Ok(()) => (Ok(OkBody::PointerMove { tab_id }), Flow::Continue),
                    Err(message) => (
                        Err(ErrorBody::new(code::UNSUPPORTED, message)),
                        Flow::Continue,
                    ),
                }
            }
            Body::PointerButton {
                tab_id,
                button,
                pressed,
                x,
                y,
            } => match ops.pointer_button(tab_id, button, pressed, x as f32, y as f32) {
                Ok(()) => (Ok(OkBody::PointerButton { tab_id }), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::UNSUPPORTED, message)),
                    Flow::Continue,
                ),
            },
            Body::PointerWheel {
                tab_id,
                x,
                y,
                delta_x,
                delta_y,
                lines,
            } => match ops.pointer_wheel(
                tab_id,
                x as f32,
                y as f32,
                delta_x as f32,
                delta_y as f32,
                lines,
            ) {
                Ok(()) => (Ok(OkBody::PointerWheel { tab_id }), Flow::Continue),
                Err(message) => (
                    Err(ErrorBody::new(code::UNSUPPORTED, message)),
                    Flow::Continue,
                ),
            },
            Body::Ping => (
                Ok(OkBody::Ping {
                    uptime_ms: self.started.elapsed().as_millis() as u64,
                }),
                Flow::Continue,
            ),
            Body::Shutdown { reason } => {
                tracing::info!(%reason, id, "shutdown requested");
                (Ok(OkBody::Shutdown), Flow::Exit)
            }
        }
    }
}

/// No window: geometry is accepted and stored by `Core`.
struct NoWindow;

impl ViewportOps for NoWindow {
    fn attach(&mut self, _geometry: &Geometry) -> Result<(), String> {
        Ok(())
    }
    fn resize(&mut self, _geometry: &Geometry) -> Result<(), String> {
        Ok(())
    }
    fn detach(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn set_page_visible(&mut self, _visible: bool) -> Result<(), String> {
        Ok(())
    }
    fn create_tab(&mut self, _tab_id: u64, _url: Option<&str>) -> Result<(), String> {
        Ok(())
    }
    fn close_tab(&mut self, _tab_id: u64) -> Result<(), String> {
        Ok(())
    }
    fn activate_tab(&mut self, _tab_id: u64) -> Result<(), String> {
        Ok(())
    }
    fn set_zoom(&mut self, _tab_id: u64, _zoom: f32) -> Result<(), String> {
        Ok(())
    }
    fn set_muted(&mut self, _tab_id: u64, _muted: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_all_muted(&mut self, _muted: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_site_muted(&mut self, _site: &str, _muted: bool) -> Result<(), String> {
        Ok(())
    }
    fn permission_decision(&mut self, _request_id: u64, _allow: bool) -> Result<(), String> {
        // No page waits in a headless host, so there is nothing to answer.
        Ok(())
    }
    fn exit_fullscreen(&mut self, _tab_id: u64) -> Result<(), String> {
        Ok(())
    }
    fn clipboard_answer(&mut self, _request_id: u64, _text: Option<String>) -> Result<(), String> {
        // No page waits in a headless host, so there is nothing to answer.
        Ok(())
    }
    fn geolocation_answer(
        &mut self,
        _request_id: u64,
        _position: Option<GeoPosition>,
    ) -> Result<(), String> {
        // No page waits in a headless host, so there is nothing to answer.
        Ok(())
    }
    fn geolocation_update(
        &mut self,
        _watch_id: u64,
        _position: Option<GeoPosition>,
    ) -> Result<(), String> {
        Ok(())
    }
    fn evaluate(
        &mut self,
        _tab_id: u64,
        _script: &str,
        _tag: &str,
        _world: Option<&str>,
    ) -> Result<(), String> {
        Err("a headless host has no page to run a script in".into())
    }
    fn page_html(&mut self, _tab_id: u64) -> Result<(), String> {
        Err("a headless host has no page to read".into())
    }
    fn inspect(
        &mut self,
        _tab_id: u64,
        _script: &str,
        _tag: &str,
        _world: Option<&str>,
        _all_frames: bool,
        _frame_ids: &[u64],
    ) -> Result<(), String> {
        Err("a headless host has no page to read".into())
    }
    fn register_assets(
        &mut self,
        _tab_id: u64,
        _token: &str,
        _directory: &str,
        _files: &[String],
    ) -> Result<(), String> {
        Err("a headless host has no page to serve a file to".into())
    }
    fn set_start_script(&mut self, _tab_id: u64, _script: &str) -> Result<(), String> {
        Err("a headless host has no page to run a script in".into())
    }
    fn watch_network(&mut self, _on: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_blocks(&mut self, _patterns: &[String]) -> Result<(), String> {
        Ok(())
    }
    fn repaint(&mut self, _tab_id: u64) -> Result<(), String> {
        Ok(())
    }
    fn navigate(&mut self, _tab_id: u64, _url: &str) -> Result<(), String> {
        Err("a headless host has no engine".into())
    }
    fn action(&mut self, _tab_id: u64, _action: NavAction) -> Result<(), String> {
        Err("a headless host has no engine".into())
    }
    fn input_key(
        &mut self,
        _tab_id: u64,
        _down: bool,
        _key: &str,
        _code: &str,
        _modifiers: u32,
        _repeat: bool,
        _text: Option<&str>,
    ) -> Result<(), String> {
        // G2's contract: the headless host accepts keys so the app's routing
        // can be tested without a display. Nothing renders, and no key is lost.
        Ok(())
    }
    fn page_focus(&mut self, _tab_id: u64, _focused: bool) -> Result<(), String> {
        Ok(())
    }
    fn pointer_move(&mut self, _tab_id: u64, _x: f32, _y: f32) -> Result<(), String> {
        // Accepted like a key: the app's routing is testable without a display.
        Ok(())
    }
    fn pointer_button(
        &mut self,
        _tab_id: u64,
        _button: u32,
        _pressed: bool,
        _x: f32,
        _y: f32,
    ) -> Result<(), String> {
        Ok(())
    }
    fn pointer_wheel(
        &mut self,
        _tab_id: u64,
        _x: f32,
        _y: f32,
        _delta_x: f32,
        _delta_y: f32,
        _lines: bool,
    ) -> Result<(), String> {
        Ok(())
    }
}

// ------------------------------------------------------------------- connection

struct Connection {
    stream: UnixStream,
}

impl Connection {
    fn connect(name: &str) -> Result<Self, String> {
        let address = SocketAddr::from_abstract_name(name.as_bytes())
            .map_err(|error| format!("socket name {name}: {error}"))?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            match UnixStream::connect_addr(&address) {
                Ok(stream) => return Ok(Self { stream }),
                Err(error) if Instant::now() < deadline => {
                    tracing::debug!(%error, "app socket not ready, retrying");
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(format!("cannot connect to {name}: {error}")),
            }
        }
    }

    fn send(&mut self, payload: &[u8]) -> io::Result<()> {
        protocol::write_frame(&mut self.stream, payload)
    }

    fn receive(&mut self) -> Result<Vec<u8>, FrameError> {
        protocol::read_frame(&mut self.stream)
    }
}

/// Sends `SIGTERM` to this process when the app dies, and refuses to run when
/// the app is already gone (the race between spawn and `prctl`).
fn install_parent_death_signal() -> Result<(), String> {
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
            return Err(format!(
                "PR_SET_PDEATHSIG: {}",
                io::Error::last_os_error()
            ));
        }
        if libc::getppid() == 1 {
            return Err("the application is already gone".into());
        }
    }
    Ok(())
}

/// Best effort: an id in a frame whose body did not decode.
fn frame_id(payload: &[u8]) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_slice(payload).ok()?;
    Some(value.get("id")?.as_u64()? as u32)
}

/// A protocol error ends the connection, except the ones the app can fix with
/// a correct frame next time.
fn is_fatal(error: &ErrorBody) -> bool {
    matches!(
        error.code.as_str(),
        code::UNSUPPORTED_VERSION | code::BAD_TOKEN | code::INVALID_FRAME
    )
}

/// Entry point of `foxium-host`.
pub fn run() -> i32 {
    let args = match Args::parse(env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("foxium-host: {message}");
            eprintln!("usage: foxium-host --socket <name> [--headless]");
            return exit::USAGE;
        }
    };

    if let Err(message) = install_parent_death_signal() {
        eprintln!("foxium-host: {message}");
        return exit::WINDOW;
    }

    let mut connection = match Connection::connect(&args.socket) {
        Ok(connection) => connection,
        Err(message) => {
            eprintln!("foxium-host: {message}");
            return exit::IO;
        }
    };

    match handshake(&mut connection) {
        Ok(()) => {}
        Err(code_hint) => {
            eprintln!("foxium-host: handshake failed: {code_hint}");
            return exit::PROTOCOL;
        }
    }

    if args.headless {
        run_headless(connection)
    } else {
        run_windowed(connection)
    }
}

/// Waits for the app's `hello`, checks the token, answers. The token came in
/// through the environment, never on the wire.
fn handshake(connection: &mut Connection) -> Result<(), String> {
    connection
        .stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|error| error.to_string())?;

    let payload = connection
        .receive()
        .map_err(|error| format!("no hello: {error}"))?;

    let id = frame_id(&payload).unwrap_or(0);
    match protocol::decode(&payload) {
        Ok(Incoming::Request {
            id,
            body: Body::Hello { token, .. },
        }) => {
            let expected = env::var("FOXIUM_HOST_TOKEN").unwrap_or_default();
            if token != expected || expected.is_empty() {
                let error = ErrorBody::new(code::BAD_TOKEN, "token does not match");
                let _ = connection.send(&protocol::response_err_payload(id, &error));
                return Err(error.code);
            }
            let ok = OkBody::Hello {
                protocol: protocol::PROTOCOL_VERSION,
                host: "foxium-host".into(),
                pid: std::process::id(),
                limits: Limits::default(),
            };
            connection
                .send(&protocol::response_ok_payload(id, &ok))
                .map_err(|error| error.to_string())?;
        }
        Ok(Incoming::Request { id, body }) => {
            let error = ErrorBody::new(code::INVALID_ARGUMENT, "hello must come first");
            let _ = connection.send(&protocol::response_err_payload(id, &error));
            return Err(format!("first request was {}", body_name(&body)));
        }
        Ok(_) => return Err("the app sent a response or event first".into()),
        Err(FrameError::Protocol(error)) => {
            let _ = connection.send(&protocol::response_err_payload(id, &error));
            return Err(error.code);
        }
        Err(error) => return Err(error.to_string()),
    }

    connection
        .stream
        .set_read_timeout(None)
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn body_name(body: &Body) -> &'static str {
    match body {
        Body::Hello { .. } => "hello",
        Body::AttachViewport { .. } => "attach_viewport",
        Body::SetViewport { .. } => "set_viewport",
        Body::DetachViewport { .. } => "detach_viewport",
        Body::InputKey { .. } => "input_key",
        Body::InputIme { .. } => "input_ime",
        Body::PageFocus { .. } => "page_focus",
        Body::CreateTab { .. } => "create_tab",
        Body::CloseTab { .. } => "close_tab",
        Body::ActivateTab { .. } => "activate_tab",
        Body::SetZoom { .. } => "set_zoom",
        Body::SetMuted { .. } => "set_muted",
        Body::SetAllMuted { .. } => "set_all_muted",
        Body::SetSiteMuted { .. } => "set_site_muted",
        Body::Evaluate { .. } => "evaluate",
        Body::PageHtml { .. } => "page_html",
        Body::Inspect { .. } => "inspect",
        Body::Repaint { .. } => "repaint",
        Body::Assets { .. } => "assets",
        Body::StartScript { .. } => "start_script",
        Body::WatchNetwork { .. } => "watch_network",
        Body::Block { .. } => "block",
        Body::Navigate { .. } => "navigate",
        Body::NavigationAction { .. } => "navigation_action",
        Body::PermissionDecision { .. } => "permission_decision",
        Body::ExitFullscreen { .. } => "exit_fullscreen",
        Body::ClipboardAnswer { .. } => "clipboard_answer",
        Body::GeolocationAnswer { .. } => "geolocation_answer",
        Body::GeolocationUpdate { .. } => "geolocation_update",
        Body::PointerMove { .. } => "pointer_move",
        Body::PointerButton { .. } => "pointer_button",
        Body::PointerWheel { .. } => "pointer_wheel",
        Body::SetPageVisible { .. } => "set_page_visible",
        Body::Ping => "ping",
        Body::Shutdown { .. } => "shutdown",
    }
}


/// One request, one response, then maybe an event. Shared by both modes.
///
/// Returns `Ok(true)` when the request asked for shutdown.
fn answer(
    core: &mut Core,
    ops: &mut dyn ViewportOps,
    write: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    seq: &AtomicU64,
    payload: &[u8],
) -> Result<bool, ()> {
    match protocol::decode(payload) {
        Ok(Incoming::Request { id, body }) => {
            let (result, flow) = core.handle(id, body, ops);
            match result {
                Ok(ok) => {
                    let attached = matches!(ok, OkBody::AttachViewport { .. });
                    let (width, height, scale) = match &ok {
                        OkBody::AttachViewport {
                            width,
                            height,
                            scale,
                            ..
                        } => (*width, *height, *scale),
                        _ => (0, 0, 0.0),
                    };
                    if write(&protocol::response_ok_payload(id, &ok)).is_err() {
                        return Err(());
                    }
                    if attached {
                        let event = EventBody::ViewportReady {
                            viewport_id: 1,
                            width,
                            height,
                            scale,
                        };
                        let sequence = seq.fetch_add(1, Ordering::Relaxed);
                        if write(&protocol::event_payload(sequence, &event)).is_err() {
                            return Err(());
                        }
                    }
                }
                Err(error) => {
                    if write(&protocol::response_err_payload(id, &error)).is_err() {
                        return Err(());
                    }
                }
            }
            Ok(flow == Flow::Exit)
        }
        Ok(Incoming::Response { .. }) | Ok(Incoming::Event { .. }) => {
            // The app has no business sending these; ignore rather than die.
            tracing::warn!("ignoring a response or event from the application");
            Ok(false)
        }
        Err(FrameError::Protocol(error)) => {
            let id = frame_id(payload).unwrap_or(0);
            let _ = write(&protocol::response_err_payload(id, &error));
            tracing::warn!(code = %error.code, "bad request");
            if is_fatal(&error) {
                return Err(());
            }
            Ok(false)
        }
        Err(error) => {
            tracing::error!(%error, "frame rejected");
            Err(())
        }
    }
}

fn run_headless(mut connection: Connection) -> i32 {
    let mut core = Core::new();
    let mut ops = NoWindow;
    let seq = AtomicU64::new(1);

    match connection.stream.set_write_timeout(Some(Duration::from_millis(500))) {
        Ok(()) => {}
        Err(error) => {
            eprintln!("foxium-host: {error}");
            return exit::IO;
        }
    }

    loop {
        let payload = match connection.receive() {
            Ok(payload) => payload,
            Err(FrameError::Closed) => {
                tracing::info!("the app closed the connection");
                return exit::OK;
            }
            Err(error) => {
                tracing::error!(%error, "connection failed");
                return exit::PROTOCOL;
            }
        };

        let stream = &mut connection.stream;
        let mut write = |payload: &[u8]| protocol::write_frame(stream, payload);
        match answer(&mut core, &mut ops, &mut write, &seq, &payload) {
            Ok(false) => {}
            Ok(true) => {
                let _ = connection.stream.shutdown(std::net::Shutdown::Both);
                return exit::OK;
            }
            Err(()) => {
                let _ = connection.stream.shutdown(std::net::Shutdown::Both);
                return exit::PROTOCOL;
            }
        }
    }
}

// ---------------------------------------------------------------------- windowed

/// Events that cross from the socket reader thread into the winit loop.
#[derive(Debug)]
pub enum Command {
    Frame(Vec<u8>),
    PeerClosed,
    /// Servo has work to do.
    Wake,
    /// A page event from a WebView delegate.
    Page(PageEvent),
}

/// The winit window and its X connection. Separate from `HostApp` so the
/// request handler can borrow the window state and the core at the same time.
struct WindowState {
    winit: Option<Window>,
    host: Option<window::HostWindow>,
    pages: Option<page::Pages>,
    proxy: Option<EventLoopProxy<Command>>,
}

impl ViewportOps for WindowState {
    fn attach(&mut self, geometry: &Geometry) -> Result<(), String> {
        let host_window = self
            .host
            .as_mut()
            .ok_or("the host window is not created yet")?;
        host_window.attach(
            geometry.parent_xid,
            geometry.x,
            geometry.y,
            geometry.width,
            geometry.height,
            geometry.background,
        )?;
        if let Some(window) = &self.winit {
            window.set_visible(true);
        }
        self.resize_pages(geometry)?;
        Ok(())
    }

    fn resize(&mut self, geometry: &Geometry) -> Result<(), String> {
        let host_window = self
            .host
            .as_mut()
            .ok_or("the host window is not created yet")?;
        host_window.resize(
            geometry.x,
            geometry.y,
            geometry.width,
            geometry.height,
            geometry.background,
        )?;
        self.resize_pages(geometry)?;
        // Paint the new size now, not when the next unrelated event wakes the
        // loop. The redraw runs in this same iteration, so the window and the
        // page never disagree for longer than one frame.
        if let Some(window) = &self.winit {
            window.request_redraw();
        }
        Ok(())
    }

    fn set_page_visible(&mut self, visible: bool) -> Result<(), String> {
        let host_window = self
            .host
            .as_mut()
            .ok_or("the host window is not created yet")?;
        host_window.set_visible(visible)?;
        if let Some(window) = &self.winit {
            window.set_visible(visible);
        }
        if visible {
            // Frames that arrived while the surface was unmapped were presented
            // into a hidden window, so the mapped surface would stay empty (a
            // new tab kept its page blank until the tab was switched away and
            // back). Paint once after mapping and the page is on screen.
            if let Some(pages) = &self.pages {
                pages.paint();
            }
        }
        Ok(())
    }

    fn create_tab(&mut self, tab_id: u64, url: Option<&str>) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        let proxy = self.proxy.clone().ok_or("no event loop proxy")?;
        pages.create_tab(tab_id, url, proxy)
    }

    fn close_tab(&mut self, tab_id: u64) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.close_tab(tab_id)?;
        pages.forget_first_frame(tab_id);
        Ok(())
    }

    fn activate_tab(&mut self, tab_id: u64) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.activate_tab(tab_id)
    }

    fn set_zoom(&mut self, tab_id: u64, zoom: f32) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.set_zoom(tab_id, zoom)
    }

    fn set_muted(&mut self, tab_id: u64, muted: bool) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.set_muted(tab_id, muted)
    }

    fn set_all_muted(&mut self, muted: bool) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.set_all_muted(muted)
    }

    fn set_site_muted(&mut self, site: &str, muted: bool) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.set_site_muted(site, muted)
    }

    fn permission_decision(&mut self, request_id: u64, allow: bool) -> Result<(), String> {
        if self.pages.is_none() {
            return Err("the engine is not ready".into());
        }
        page::answer_permission(request_id, allow)
    }

    fn exit_fullscreen(&mut self, tab_id: u64) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.exit_fullscreen(tab_id)
    }

    fn clipboard_answer(&mut self, request_id: u64, text: Option<String>) -> Result<(), String> {
        if self.pages.is_none() {
            return Err("the engine is not ready".into());
        }
        page::answer_clipboard(request_id, text)
    }

    fn geolocation_answer(
        &mut self,
        request_id: u64,
        position: Option<GeoPosition>,
    ) -> Result<(), String> {
        if self.pages.is_none() {
            return Err("the engine is not ready".into());
        }
        page::answer_geolocation(request_id, position)
    }

    fn geolocation_update(
        &mut self,
        watch_id: u64,
        position: Option<GeoPosition>,
    ) -> Result<(), String> {
        if self.pages.is_none() {
            return Err("the engine is not ready".into());
        }
        page::geolocation_update(watch_id, position)
    }

    fn evaluate(
        &mut self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
    ) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.evaluate(tab_id, script, tag, world)
    }

    fn page_html(&mut self, tab_id: u64) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.page_html(tab_id)
    }

    fn inspect(
        &mut self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
        all_frames: bool,
        frame_ids: &[u64],
    ) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.inspect(tab_id, script, tag, world, all_frames, frame_ids)
    }

    fn register_assets(
        &mut self,
        tab_id: u64,
        token: &str,
        directory: &str,
        files: &[String],
    ) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.register_assets(tab_id, token, directory, files)
    }

    fn set_start_script(&mut self, tab_id: u64, script: &str) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.set_start_script(tab_id, script)
    }

    fn watch_network(&mut self, on: bool) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.watch_network(on);
        Ok(())
    }

    fn set_blocks(&mut self, patterns: &[String]) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.set_blocks(patterns)
    }

    /// Presents the picture the engine already has once more. No resize, so
    /// nothing is cleared: a page that finished loading is on screen at once.
    fn repaint(&mut self, tab_id: u64) -> Result<(), String> {
        let pages = self.pages.as_ref().ok_or("the engine is not ready")?;
        if tab_id != pages.active_tab() {
            return Err(format!("tab {tab_id} is not the active one"));
        }
        pages.paint();
        if let Some(window) = &self.winit {
            window.request_redraw();
        }
        Ok(())
    }

    fn navigate(&mut self, tab_id: u64, url: &str) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.navigate(tab_id, url)
    }

    fn action(&mut self, tab_id: u64, action: NavAction) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.action(tab_id, action)
    }

    fn input_key(
        &mut self,
        tab_id: u64,
        down: bool,
        key: &str,
        code: &str,
        modifiers: u32,
        repeat: bool,
        text: Option<&str>,
    ) -> Result<(), String> {
        let pages = self.pages.as_ref().ok_or("the engine is not ready")?;
        pages.key(tab_id, down, key, code, modifiers, repeat, text);
        Ok(())
    }

    fn page_focus(&mut self, tab_id: u64, focused: bool) -> Result<(), String> {
        let pages = self.pages.as_mut().ok_or("the engine is not ready")?;
        pages.set_focus(tab_id, focused)
    }

    fn pointer_move(&mut self, _tab_id: u64, x: f32, y: f32) -> Result<(), String> {
        let pages = self.pages.as_ref().ok_or("the engine is not ready")?;
        pages.mouse_move(x, y);
        Ok(())
    }

    fn pointer_button(
        &mut self,
        _tab_id: u64,
        button: u32,
        pressed: bool,
        x: f32,
        y: f32,
    ) -> Result<(), String> {
        let pages = self.pages.as_ref().ok_or("the engine is not ready")?;
        pages.mouse_button(page::mouse_button(button), pressed, x, y);
        Ok(())
    }

    fn pointer_wheel(
        &mut self,
        _tab_id: u64,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
        lines: bool,
    ) -> Result<(), String> {
        let pages = self.pages.as_ref().ok_or("the engine is not ready")?;
        pages.wheel(x, y, delta_x, delta_y, lines);
        Ok(())
    }

    fn detach(&mut self) -> Result<(), String> {
        match self.host.as_mut() {
            Some(host_window) => host_window.detach(),
            None => Ok(()),
        }
    }
}

impl WindowState {
    fn close(&mut self) {
        self.pages = None;
        if let Some(mut host_window) = self.host.take() {
            host_window.close();
        }
        self.winit = None;
    }

    /// The page area is in device pixels and starts at (0, 0) inside the
    /// host window: the window itself is already placed at x/y.
    fn resize_pages(&mut self, geometry: &Geometry) -> Result<(), String> {
        let Some(pages) = self.pages.as_mut() else {
            return Ok(());
        };
        pages.resize(
            winit::dpi::PhysicalSize::new(geometry.width, geometry.height),
            geometry.scale,
        )
    }
}

struct HostApp {
    shared: Arc<Mutex<UnixStream>>,
    core: Core,
    seq: AtomicU64,
    window: WindowState,
    proxy: Option<EventLoopProxy<Command>>,
    /// Set while any page asks for a running loop (media, animations).
    animating: bool,
    /// Keeps the loop awake while Servo keeps delivering frames.
    ///
    /// `notify_animating_changed` is not sent for a playing video in this
    /// Servo version, so the loop slept after the first frame and the picture
    /// froze while the clock kept running. Every new frame moves this deadline, so
    /// the loop runs while frames arrive and sleeps again, without polling, as soon
    /// as they stop.
    frame_keepalive: Option<std::time::Instant>,
    /// When the next paint may start. Servo reports a new frame as soon as a
    /// paint ends, so without this a redraw requested on that report ran the
    /// next paint at once: the loop painted at CPU speed (about 800 frames per
    /// second) and `requestAnimationFrame` of an animation such as Ruffle's
    /// tick loop ran that often too (G7.3).
    next_frame: Option<std::time::Instant>,
    /// A frame was reported while the loop was still inside the frame interval.
    /// The loop paints it when the interval is over.
    frame_pending: bool,
}

/// The shortest time between two paints: 125 Hz at most, so a paint that
/// reports a new frame cannot start the next one at once. The real rate is set
/// by what a paint costs; about 35 frames per second were measured under Xephyr
/// with the software renderer (G7.3).
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(8);

impl HostApp {
    /// Sends one page event to the app and repaints after a new frame.
    fn on_page_event(&mut self, event: &PageEvent) {
        match event {
            PageEvent::FrameReady { tab_id } => {
                // Only ask for a redraw. Painting here as well meant two full
                // renders per frame, and it ran inside Servo's own callback,
                // which is where a playing video could stall the page.
                self.frame_keepalive = Some(
                    std::time::Instant::now() + std::time::Duration::from_millis(500),
                );
                self.frame_pending = true;
                // A redraw inside the interval waits for its deadline: a paint
                // here would report the next frame immediately and the loop
                // would never sleep.
                let now = std::time::Instant::now();
                let due = self.next_frame.map(|at| now >= at).unwrap_or(true);
                if due {
                    self.frame_pending = false;
                    self.next_frame = Some(now + FRAME_INTERVAL);
                    if let Some(window) = &self.window.winit {
                        window.request_redraw();
                    }
                }
                let first = self
                    .window
                    .pages
                    .as_ref()
                    .map(|pages| pages.mark_first_frame(*tab_id))
                    .unwrap_or(false);
                if first {
                    self.report(&EventBody::FirstFrame { tab_id: *tab_id });
                }
            }
            PageEvent::Url { tab_id, url } => self.report(&EventBody::UrlChanged {
                tab_id: *tab_id,
                url: url.clone(),
            }),
            PageEvent::ScriptError {
                tab_id,
                tag,
                message,
            } => self.report(&EventBody::ScriptError {
                tab_id: *tab_id,
                tag: tag.clone(),
                message: message.clone(),
            }),
            PageEvent::Console {
                tab_id,
                level,
                message,
            } => self.report(&EventBody::Console {
                tab_id: *tab_id,
                level: level.clone(),
                message: message.clone(),
            }),
            PageEvent::Inspect { tab_id, tag, json } => {
                // A tree of a huge page can be long; the panel shows the first
                // part and the rest is cut here, so one message stays bounded.
                let json: String = json.chars().take(MAX_INSPECT_CHARS).collect();
                self.report(&EventBody::Inspect {
                    tab_id: *tab_id,
                    tag: tag.clone(),
                    json,
                })
            }
            PageEvent::Html { tab_id, html } => {
                // One page is enough for any human to read; the rest is cut.
                let html: String = html.chars().take(MAX_HTML_CHARS).collect();
                self.report(&EventBody::Html {
                    tab_id: *tab_id,
                    html,
                })
            }
            PageEvent::Response {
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
            } => {
                // The address and every step of the chain are cut to what the
                // protocol carries, so a hostile server cannot grow a message.
                let url: String = url.chars().take(crate::protocol::MAX_URL_BYTES).collect();
                let redirect_url = redirect_url
                    .as_ref()
                    .map(|text| text.chars().take(crate::protocol::MAX_URL_BYTES).collect());
                let url_list: Vec<String> = url_list
                    .iter()
                    .take(20)
                    .map(|step| step.chars().take(crate::protocol::MAX_URL_BYTES).collect())
                    .collect();
                let status_text: String = status_text.chars().take(64).collect();
                let error = error
                    .as_ref()
                    .map(|text| text.chars().take(200).collect::<String>());
                self.report(&EventBody::NetworkResponse {
                    tab_id: *tab_id,
                    request_id: request_id.chars().take(64).collect(),
                    finished: *finished,
                    method: method.clone(),
                    url,
                    destination: destination.clone(),
                    main_frame: *main_frame,
                    redirects: *redirects,
                    status: *status,
                    status_text,
                    url_list,
                    headers: headers.clone(),
                    from_cache: *from_cache,
                    aborted: *aborted,
                    error,
                    redirect_url,
                    at: *at,
                })
            }
            PageEvent::Request {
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
            } => {
                // A web address is long at most; the row keeps the start.
                let url: String = url.chars().take(crate::protocol::MAX_URL_BYTES).collect();
                let referrer: String = referrer
                    .chars()
                    .take(crate::protocol::MAX_URL_BYTES)
                    .collect();
                self.report(&EventBody::Request {
                    tab_id: *tab_id,
                    request_id: request_id.chars().take(64).collect(),
                    method: method.clone(),
                    url,
                    destination: destination.clone(),
                    main_frame: *main_frame,
                    redirect: *redirect,
                    referrer,
                    headers: headers.clone(),
                    blocked: *blocked,
                    at: *at,
                })
            }
            PageEvent::Title { tab_id, title } => {
                let title = title.clone().map(|title| {
                    if title.len() > crate::protocol::MAX_TITLE_BYTES {
                        title.chars().take(200).collect()
                    } else {
                        title
                    }
                });
                self.report(&EventBody::TitleChanged {
                    tab_id: *tab_id,
                    title,
                });
            }
            PageEvent::Load { tab_id, status } => {
                tracing::info!(tab_id, ?status, "load status");
                if *status == LoadState::Started {
                    if let Some(pages) = self.window.pages.as_mut() {
                        pages.forget_network_requests(*tab_id);
                    }
                }
                self.report(&EventBody::LoadStatus {
                    tab_id: *tab_id,
                    status: *status,
                });
            }
            PageEvent::History {
                tab_id,
                can_go_back,
                can_go_forward,
            } => self.report(&EventBody::HistoryChanged {
                tab_id: *tab_id,
                can_go_back: *can_go_back,
                can_go_forward: *can_go_forward,
            }),
            PageEvent::Animating { tab_id, animating } => {
                tracing::debug!(tab_id, animating, "page animating");
                self.animating = *animating;
                if let Some(window) = &self.window.winit {
                    window.request_redraw();
                }
            }
            PageEvent::Fullscreen {
                tab_id,
                is_fullscreen,
            } => self.report(&EventBody::Fullscreen {
                tab_id: *tab_id,
                is_fullscreen: *is_fullscreen,
            }),
            PageEvent::Permission {
                tab_id,
                request_id,
                origin,
                feature,
            } => self.report(&EventBody::Permission {
                tab_id: *tab_id,
                request_id: *request_id,
                origin: origin.clone(),
                feature: feature.clone(),
            }),
            PageEvent::ClipboardRead {
                tab_id,
                request_id,
                origin,
                user_paste,
            } => self.report(&EventBody::ClipboardRead {
                tab_id: *tab_id,
                request_id: *request_id,
                origin: origin.clone(),
                user_paste: *user_paste,
            }),
            PageEvent::ClipboardWrite { tab_id, text } => self.report(&EventBody::ClipboardWrite {
                tab_id: *tab_id,
                text: text.clone(),
            }),
            PageEvent::ClipboardClear { tab_id } => self.report(&EventBody::ClipboardClear {
                tab_id: *tab_id,
            }),
            PageEvent::Notification {
                tab_id,
                origin,
                title,
                body,
                tag,
            } => self.report(&EventBody::Notification {
                tab_id: *tab_id,
                origin: origin.clone(),
                title: title.clone(),
                body: body.clone(),
                tag: tag.clone(),
            }),
            PageEvent::GeolocationRequest {
                tab_id,
                request_id,
                origin,
                high_accuracy,
            } => self.report(&EventBody::GeolocationRequest {
                tab_id: *tab_id,
                request_id: *request_id,
                origin: origin.clone(),
                high_accuracy: *high_accuracy,
            }),
            PageEvent::GeolocationWatchStart {
                tab_id,
                watch_id,
                origin,
                high_accuracy,
            } => self.report(&EventBody::GeolocationWatchStart {
                tab_id: *tab_id,
                watch_id: *watch_id,
                origin: origin.clone(),
                high_accuracy: *high_accuracy,
            }),
            PageEvent::GeolocationWatchStop { tab_id, watch_id } => {
                self.report(&EventBody::GeolocationWatchStop {
                    tab_id: *tab_id,
                    watch_id: *watch_id,
                })
            }
            PageEvent::Crashed { tab_id, reason } => {
                tracing::error!(tab_id, %reason, "page crashed");
                self.report(&EventBody::PageCrashed {
                    tab_id: *tab_id,
                    reason: reason.clone(),
                });
            }
        }
    }

    fn send(&self, payload: &[u8]) {
        if let Ok(stream) = self.shared.lock() {
            if let Err(error) = protocol::write_frame(&mut &*stream, payload) {
                tracing::warn!(%error, "cannot write to the app");
            }
        }
    }

    fn report(&self, body: &EventBody) {
        let sequence = self.seq.fetch_add(1, Ordering::Relaxed);
        self.send(&protocol::event_payload(sequence, body));
    }
}

impl ApplicationHandler<Command> for HostApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.winit.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title("Foxium page")
            .with_decorations(false)
            .with_visible(false)
            .with_inner_size(winit::dpi::PhysicalSize::new(1u32, 1u32));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => window,
            Err(error) => {
                tracing::error!(%error, "cannot create the host window");
                event_loop.exit();
                return;
            }
        };

        let xid = match window.window_handle().map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Xlib(handle)) => handle.window,
            Ok(other) => {
                tracing::error!(handle = ?other, "not an Xlib window");
                event_loop.exit();
                return;
            }
            Err(error) => {
                tracing::error!(%error, "no window handle");
                event_loop.exit();
                return;
            }
        };

        match window::HostWindow::open(xid) {
            Ok(host_window) => {
                tracing::info!(xid, "host window created");
                self.window.host = Some(host_window);
            }
            Err(message) => {
                tracing::error!(%message, "cannot open X11");
                event_loop.exit();
                return;
            }
        }

        // Servo paints into this window. A failure here is fatal for the host:
        // the app sees a stopped host and its own crash panel, not a blank page.
        let size = window.inner_size();
        let proxy = match self.proxy.clone() {
            Some(proxy) => proxy,
            None => {
                tracing::error!("no event loop proxy");
                event_loop.exit();
                return;
            }
        };
        let config_dir = env::var("FOXIUM_HOST_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("foxium-host"));
        match page::Pages::new(
            event_loop,
            &window,
            size,
            window.scale_factor() as f32,
            config_dir,
            proxy,
        ) {
            Ok(pages) => self.window.pages = Some(pages),
            Err(message) => {
                tracing::error!(%message, "cannot start the engine");
                event_loop.exit();
                return;
            }
        }

        self.window.winit = Some(window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Command) {
        match event {
            Command::PeerClosed => {
                tracing::info!("the app closed the connection");
                event_loop.exit();
            }
            Command::Frame(payload) => {
                let shared = self.shared.clone();
                let mut write = |payload: &[u8]| -> io::Result<()> {
                    let stream = shared
                        .lock()
                        .map_err(|_| io::Error::other("socket lock"))?;
                    protocol::write_frame(&mut &*stream, payload)
                };
                match answer(
                    &mut self.core,
                    &mut self.window,
                    &mut write,
                    &self.seq,
                    &payload,
                ) {
                    Ok(false) => {}
                    Ok(true) => event_loop.exit(),
                    Err(()) => event_loop.exit(),
                }
            }
            Command::Wake => {
                if let Some(pages) = self.window.pages.as_mut() {
                    pages.spin();
                }
            }
            Command::Page(event) => self.on_page_event(&event),
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => {
                if let Some(pages) = self.window.pages.as_ref() {
                    pages.paint();
                }
            }
            WindowEvent::Resized(size) => {
                // The app owns the geometry; a winit resize is only a report.
                tracing::debug!(width = size.width, height = size.height, "window resized");
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // A playing video or an animation needs the loop to keep running: Servo
        // delivers its frames only while it is spun, so a loop that sleeps here
        // freezes playback on the first frame. Idle pages keep `Wait`, so the
        // host stays asleep and costs nothing.
        let frames_flowing = self
            .frame_keepalive
            .map(|until| std::time::Instant::now() < until)
            .unwrap_or(false);
        if self.animating || frames_flowing {
            if let Some(pages) = self.window.pages.as_mut() {
                pages.spin();
            }
            let now = std::time::Instant::now();
            if self.frame_pending && self.next_frame.map(|at| now >= at).unwrap_or(true) {
                self.frame_pending = false;
                self.next_frame = Some(now + FRAME_INTERVAL);
                if let Some(window) = &self.window.winit {
                    window.request_redraw();
                }
            }
            // The frame interval at most: `Poll` would spin the core for
            // nothing. A pending frame wakes the loop at its own deadline.
            let wake = match self.next_frame {
                Some(at) if self.frame_pending && at > now => at,
                _ => now + FRAME_INTERVAL,
            };
            event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
        } else {
            // No polling: the loop blocks until the socket, a window event or the
            // app asks for something. Pointer input is already on the X connection
            // by the time this runs, so it is never held back while the loop idles.
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.window.close();
        if let Ok(stream) = self.shared.lock() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn run_windowed(connection: Connection) -> i32 {
    let event_loop = match EventLoop::<Command>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            tracing::error!(%error, "cannot create the event loop (no display?)");
            return exit::WINDOW;
        }
    };

    let shared = Arc::new(Mutex::new(connection.stream));
    let proxy = event_loop.create_proxy();

    // The reader gets its own handle: the write half stays lockable while a
    // frame is being read.
    let reader_stream = match shared.lock().map(|stream| stream.try_clone()) {
        Ok(Ok(stream)) => stream,
        _ => {
            tracing::error!("cannot clone the socket");
            return exit::IO;
        }
    };
    spawn_reader(reader_stream, proxy.clone());

            let mut app = HostApp {
            shared,
            core: Core::new(),
            seq: AtomicU64::new(1),
            window: WindowState {
                winit: None,
                host: None,
                pages: None,
                proxy: Some(proxy.clone()),
            },
            proxy: Some(proxy),
            animating: false,
            frame_keepalive: None,
            next_frame: None,
            frame_pending: false,
        };

    let result = event_loop.run_app(&mut app);
    let _ = &app;
    app.window.close();
    match result {
        Ok(()) => exit::OK,
        Err(error) => {
            tracing::error!(%error, "the event loop failed");
            exit::WINDOW
        }
    }
}

fn spawn_reader(mut stream: UnixStream, proxy: EventLoopProxy<Command>) {
    thread::spawn(move || loop {
        match protocol::read_frame(&mut stream) {
            Ok(payload) => {
                if proxy.send_event(Command::Frame(payload)).is_err() {
                    return;
                }
            }
            Err(FrameError::Closed) => {
                let _ = proxy.send_event(Command::PeerClosed);
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "read failed");
                let _ = proxy.send_event(Command::PeerClosed);
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_need_a_socket() {
        assert!(Args::parse(["prog".to_string()].into_iter()).is_err());
        assert!(Args::parse(["prog".to_string(), "--socket".to_string()].into_iter()).is_err());
        assert!(Args::parse(
            ["prog".to_string(), "--bogus".to_string()].into_iter()
        )
        .is_err());
    }

    #[test]
    fn args_parse_a_headless_host() {
        let args = Args::parse(
            ["--socket".to_string(), "foxium.abc".to_string(), "--headless".to_string()]
                .into_iter(),
        )
        .expect("args parse");
        assert_eq!(args.socket, "foxium.abc");
        assert!(args.headless);
    }

    #[test]
    fn hello_twice_is_busy_not_a_panic() {
        let mut core = Core::new();
        let mut ops = NoWindow;
        let body = Body::Hello {
            protocol: protocol::PROTOCOL_VERSION,
            min_protocol: protocol::PROTOCOL_VERSION,
            token: "0123456789abcdef0123456789abcdef".into(),
            app_version: "test".into(),
        };
        let (result, flow) = core.handle(1, body, &mut ops);
        assert_eq!(result.expect_err("busy").code, code::BUSY);
        assert_eq!(flow, Flow::Continue);
    }

    #[test]
    fn set_before_attach_is_an_error() {
        let mut core = Core::new();
        let mut ops = NoWindow;
        let (result, _) = core.handle(
            2,
            Body::SetViewport {
                viewport_id: 1,
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                scale: 1.0,
                background: 0,
            },
            &mut ops,
        );
        assert_eq!(
            result.expect_err("not attached").code,
            code::INVALID_ARGUMENT
        );
    }

    #[test]
    fn mute_unknown_tab_is_rejected() {
        let mut core = Core::new();
        let mut ops = NoWindow;
        let (result, _) = core.handle(
            4,
            Body::SetMuted {
                tab_id: 7,
                muted: true,
            },
            &mut ops,
        );
        assert_eq!(result.expect_err("unknown tab").code, code::INVALID_ARGUMENT);
    }

    #[test]
    fn mute_all_is_accepted_without_a_window() {
        let mut core = Core::new();
        let mut ops = NoWindow;
        let (result, _) = core.handle(5, Body::SetAllMuted { muted: true }, &mut ops);
        assert_eq!(result.expect("mute all"), OkBody::SetAllMuted { muted: true });
    }

    #[test]
    fn site_mute_is_accepted_without_a_window() {
        let mut core = Core::new();
        let mut ops = NoWindow;
        let (result, _) = core.handle(
            6,
            Body::SetSiteMuted {
                site: "https://example.com".into(),
                muted: true,
            },
            &mut ops,
        );
        assert_eq!(
            result.expect("site mute"),
            OkBody::SetSiteMuted {
                site: "https://example.com".into(),
                muted: true,
            }
        );
    }

    #[test]
    fn shutdown_is_reported_as_exit() {
        let mut core = Core::new();
        let mut ops = NoWindow;
        let (result, flow) = core.handle(
            3,
            Body::Shutdown {
                reason: "done".into(),
            },
            &mut ops,
        );
        assert!(result.is_ok());
        assert_eq!(flow, Flow::Exit);
    }

    #[test]
    fn only_version_and_token_errors_are_fatal() {
        assert!(is_fatal(&ErrorBody::new(code::UNSUPPORTED_VERSION, "x")));
        assert!(is_fatal(&ErrorBody::new(code::BAD_TOKEN, "x")));
        assert!(!is_fatal(&ErrorBody::new(code::UNKNOWN_TYPE, "x")));
        assert!(!is_fatal(&ErrorBody::new(code::INVALID_JSON, "x")));
        assert!(!is_fatal(&ErrorBody::new(code::INVALID_ARGUMENT, "x")));
    }
}
