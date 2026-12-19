//! Foxium control protocol, version 2.
//!
//! One app process talks to one engine-host process over an abstract Unix
//! socket. Every frame is a length-prefixed JSON object. Every frame is
//! checked before it is used: version, kind, type, field caps and ranges.
//!
//! The envelope follows `M1_IPC_PROTOCOL.md`:
//!
//! ```json
//! {"v":2,"kind":"request","id":7,"body":{"type":"ping"}}
//! {"v":2,"kind":"response","id":7,"ok":{"type":"ping","uptime_ms":12}}
//! {"v":2,"kind":"event","seq":3,"body":{"type":"log","level":"info","message":"attached"}}
//! ```
//!
//! The body is a closed set. An unknown request type is answered with
//! `unsupported`; an unknown event is logged and dropped. Nothing on the wire
//! runs a program, opens a path, or carries a file descriptor.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Protocol version implemented by both sides.
pub const PROTOCOL_VERSION: u16 = 2;
/// Smallest frame payload: `{}`.
pub const MIN_FRAME_BYTES: usize = 2;
/// Largest frame payload. A larger prefix closes the connection before allocation.
pub const MAX_FRAME_BYTES: usize = 65_536;
pub const MAX_KEY_BYTES: usize = 64;
pub const MAX_URL_BYTES: usize = 4_096;
pub const MAX_TITLE_BYTES: usize = 512;
/// The largest script the app may run in a page. A content script bundle of
/// 1 MiB is far more than the extension system needs.
pub const MAX_SCRIPT_BYTES: usize = 1024 * 1024;
pub const MAX_IME_TEXT_BYTES: usize = 4_096;
/// The largest clipboard text that crosses between the app and the host.
///
/// A frame is 64 KiB, and JSON escaping can grow text up to six times, so the
/// text itself stays small. A longer clipboard is refused with a message
/// instead of being cut silently. See `docs/G8_M4_RESULTS.md`.
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024;
pub const MAX_REASON_BYTES: usize = 1_024;
pub const MAX_ERROR_MESSAGE_BYTES: usize = 256;
pub const MAX_SIZE: u32 = 16_384;
pub const MIN_SCALE: f32 = 0.5;
pub const MAX_SCALE: f32 = 4.0;
/// Page zoom range: 25 % to 500 %. The steps the wheel uses are in the app.
pub const MIN_ZOOM: f32 = 0.25;
pub const MAX_ZOOM: f32 = 5.0;

/// Modifier bits of `input_key.modifiers`, least significant first.
///
/// The key and the modifier state are separate: Shift+A is the key `A` with
/// `SHIFT` set, never a key named `Shift_A`. G4.1 added the lock and AltGr bits;
/// they are append-only, so an older app and a newer host still agree.
pub mod modifiers {
    pub const SHIFT: u32 = 1 << 0;
    pub const CONTROL: u32 = 1 << 1;
    pub const ALT: u32 = 1 << 2;
    pub const SUPER: u32 = 1 << 3;
    pub const CAPS_LOCK: u32 = 1 << 4;
    pub const NUM_LOCK: u32 = 1 << 5;
    pub const ALT_GRAPH: u32 = 1 << 6;
    pub const ALL: u32 = SHIFT | CONTROL | ALT | SUPER | CAPS_LOCK | NUM_LOCK | ALT_GRAPH;
}

/// Error codes of `M1_IPC_PROTOCOL.md` §8.
pub mod code {
    pub const INVALID_FRAME: &str = "invalid_frame";
    pub const INVALID_JSON: &str = "invalid_json";
    pub const UNSUPPORTED_VERSION: &str = "unsupported_version";
    pub const UNKNOWN_TYPE: &str = "unknown_type";
    pub const UNSUPPORTED: &str = "unsupported";
    pub const INVALID_ARGUMENT: &str = "invalid_argument";
    pub const LIMIT_EXCEEDED: &str = "limit_exceeded";
    pub const BAD_TOKEN: &str = "bad_token";
    pub const BUSY: &str = "busy";
    pub const IO: &str = "io";
    pub const INTERNAL: &str = "internal";
}

/// An error frame body. The message never contains a path or a backtrace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

impl ErrorBody {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        let mut message = message.into();
        if message.len() > MAX_ERROR_MESSAGE_BYTES {
            message.truncate(MAX_ERROR_MESSAGE_BYTES);
        }
        Self {
            code: code.to_string(),
            message,
        }
    }
}

/// Limits the host advertises so the app does not guess.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub max_frame_bytes: u32,
    pub max_viewports: u32,
    pub max_tabs: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            max_viewports: 4,
            max_tabs: 64,
        }
    }
}

/// Request bodies: application to engine host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Body {
    Hello {
        protocol: u16,
        min_protocol: u16,
        token: String,
        app_version: String,
    },
    AttachViewport {
        viewport_id: u32,
        parent_xid: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        scale: f32,
        /// Page background as `0xRRGGBB`, so the surface matches the theme
        /// before the engine paints.
        background: u32,
    },
    SetViewport {
        viewport_id: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        scale: f32,
        background: u32,
    },
    DetachViewport {
        viewport_id: u32,
    },
    /// One full key event. Shortcuts never reach this message: the app
    /// consumes them first (`M2_INPUT_AND_HOST.md` §1.5).
    InputKey {
        tab_id: u64,
        state: KeyState,
        key: String,
        code: String,
        modifiers: u32,
        repeat: bool,
        text: Option<String>,
    },
    /// Commit or preedit text from the GTK input method.
    InputIme {
        tab_id: u64,
        kind: ImeKind,
        text: String,
        cursor: i32,
    },
    PageFocus {
        tab_id: u64,
        focused: bool,
    },
    /// G3: a real page for this tab. The host builds one WebView per tab.
    ///
    /// `url` is what the page starts with. It is part of the create request so
    /// the first load cannot race the initial `about:blank` of a new WebView.
    CreateTab {
        tab_id: u64,
        #[serde(default)]
        url: Option<String>,
    },
    CloseTab {
        tab_id: u64,
    },
    ActivateTab {
        tab_id: u64,
    },
    /// Page zoom of one tab, independent of the window and of the display.
    ///
    /// `zoom` is a factor: 1.0 is 100 %. The host applies it through Servo's
    /// page zoom, which reflows the page and changes `devicePixelRatio`; it is
    /// not an image scale. The host clamps to `MIN_ZOOM..=MAX_ZOOM`.
    SetZoom {
        tab_id: u64,
        zoom: f32,
    },
    /// Mutes or unmutes the media of one tab. The mute is per browser
    /// context: it changes only sound inside Foxium and never the system mix.
    SetMuted {
        tab_id: u64,
        muted: bool,
    },
    /// Mutes or unmutes every media instance of this host process. The state
    /// also applies to media that a page creates later.
    SetAllMuted {
        muted: bool,
    },
    /// Remembers a muted website origin in the media backend. The backend uses
    /// it when a page creates new media, so the site starts silent.
    SetSiteMuted {
        site: String,
        muted: bool,
    },
    /// G5: runs JavaScript in one tab's page, on the page's own thread.
    ///
    /// With no `world`, the script runs in the page's own JavaScript world
    /// (extension documents and the developer tools). With `world`, it runs in
    /// the isolated world named by that string: an extension's content script
    /// world, which has a separate global object from the page. `tag` names the
    /// caller in errors (`ext:<id>`).
    Evaluate {
        tab_id: u64,
        script: String,
        #[serde(default)]
        tag: String,
        #[serde(default)]
        world: Option<String>,
    },
    /// G5.4: asks for the HTML of one page, for the Elements view. The answer
    /// comes back as an `html` event.
    PageHtml {
        tab_id: u64,
    },
    /// G5.4: runs `script` in one page and returns the text it evaluates to,
    /// for the Developer tools. `tag` comes back with the answer, so the app
    /// knows a DOM tree from a styles read.
    Inspect {
        tab_id: u64,
        script: String,
        #[serde(default)]
        tag: String,
        /// G8 M13: an isolated world name, or `None` for the page world.
        #[serde(default)]
        world: Option<String>,
        /// G8 M13: run in every same-origin frame this tab can reach.
        #[serde(default)]
        all_frames: bool,
        /// G8 M13: explicit frame ids; empty with `all_frames == false` means
        /// the top frame.
        #[serde(default)]
        frame_ids: Vec<u64>,
    },
    /// G5.5: asks the engine to paint one page once more. The size does not
    /// change; the picture the engine already has is presented again.
    Repaint {
        tab_id: u64,
    },
    /// G5.6: lets the page of this tab load the files of one extension.
    ///
    /// The engine keeps `directory` under `token`, and answers a request for
    /// `http://127.0.0.1:<asset port>/x/<token>/<file>` with the file itself
    /// when `files` covers it. No socket is opened: the answer comes from the
    /// engine's web-resource hook. A page that is gone takes its token with
    /// it (`close_tab` drops every grant of the tab).
    Assets {
        tab_id: u64,
        token: String,
        directory: String,
        #[serde(default)]
        files: Vec<String>,
    },
    /// G7: a script that runs before the scripts of the tab's own document.
    ///
    /// The engine has no separate binding layer, so it puts the script into the
    /// document it serves for this tab from the asset table, as the first
    /// script of the page. An extension document therefore has `chrome` before
    /// its own scripts run, as it does in Chrome. An empty script removes it.
    StartScript {
        tab_id: u64,
        script: String,
    },
    /// G6: turns the observer of the Network view on or off. While it is off,
    /// the engine reports no request at all, so a closed panel costs nothing.
    WatchNetwork {
        on: bool,
    },
    /// G6/G7.2: the address rules a load is cancelled against, in order.
    /// A line is an encoded rule (see [`crate::rules`]); a line without one is
    /// a lowercase substring to block, which is the Network view's own form.
    /// A matching load is cancelled before the network. An empty list blocks
    /// nothing.
    Block {
        #[serde(default)]
        patterns: Vec<String>,
    },
    /// A normalised, absolute URL. The host checks the scheme again.
    Navigate {
        tab_id: u64,
        url: String,
    },
    /// Pointer moved over the page, in device pixels inside the viewport.
    PointerMove {
        tab_id: u64,
        x: f64,
        y: f64,
    },
    /// A page button went down or up. `button` is the X11 number.
    PointerButton {
        tab_id: u64,
        button: u32,
        pressed: bool,
        x: f64,
        y: f64,
    },
    /// A wheel step. `lines` says whether the deltas are in wheel lines.
    PointerWheel {
        tab_id: u64,
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        lines: bool,
    },
    NavigationAction {
        tab_id: u64,
        action: NavAction,
    },
    /// G8.3: the user's answer to one permission prompt.
    ///
    /// `request_id` is the id the engine gave in the `permission` event. The
    /// page's script thread waits for exactly this answer; a decision for an id
    /// that is not pending is refused, so an old or guessed id cannot grant
    /// anything.
    PermissionDecision {
        request_id: u64,
        allow: bool,
    },
    /// G8.4: the app's answer to a clipboard read.
    ///
    /// The host keeps the page's `StringRequest` while the app decides and
    /// reads the system clipboard, so the host loop never blocks. `text` is
    /// `None` when the browser refused the read or the app could not answer;
    /// the page's promise then rejects, it never receives a fake empty string.
    ClipboardAnswer {
        request_id: u64,
        text: Option<String>,
    },
    /// G8.5: the app's answer to one geolocation request.
    ///
    /// `position` is `None` when no provider could give a position: GeoClue is
    /// absent, disabled, or refused the request. The page then gets
    /// `POSITION_UNAVAILABLE` with the provider's reason. It never receives
    /// invented coordinates.
    GeolocationAnswer {
        request_id: u64,
        position: Option<GeoPosition>,
    },
    /// G8.5: one update for a running geolocation watch.
    ///
    /// A watch stays open until the page clears it or its document goes away,
    /// so this can arrive many times. `position` is `None` for a provider
    /// error; the watch keeps running, as the specification requires.
    GeolocationUpdate {
        watch_id: u64,
        position: Option<GeoPosition>,
    },
    /// G8.3: makes the page leave fullscreen.
    ///
    /// The page asks for fullscreen through the Fullscreen API and the engine
    /// reports it. The browser also has to be able to end it on its own: the
    /// Escape key, a tab switch, a closed tab or a window manager that refused
    /// the request. This runs the page's own exit path, so
    /// `document.fullscreenElement` and `fullscreenchange` stay correct.
    ExitFullscreen {
        tab_id: u64,
    },
    /// G4: shows or hides the whole page surface.
    ///
    /// The app owns the page area. While a tab shows the Foxium new-tab view
    /// there is no page to see, so the app hides the engine window and paints
    /// its own view in that space. Nothing about the pages changes; only the X
    /// child window is unmapped or mapped again.
    SetPageVisible {
        visible: bool,
    },
    Ping,
    Shutdown {
        reason: String,
    },
}

/// One position, as the app's provider reported it.
///
/// Only plain numbers cross the process boundary: no Servo type, no D-Bus
/// value, nothing that carries a handle. Every field is checked on the way in
/// (`Body::validate`), so a broken provider cannot put a NaN into a page.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GeoPosition {
    /// Degrees north of the equator, -90 to 90.
    pub latitude: f64,
    /// Degrees east of the prime meridian, -180 to 180.
    pub longitude: f64,
    /// The radius of uncertainty in meters, 0 or more.
    pub accuracy: f64,
    /// Meters above the WGS84 ellipsoid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub altitude: Option<f64>,
    /// Accuracy of `altitude` in meters, 0 or more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub altitude_accuracy: Option<f64>,
    /// Degrees clockwise from true north, 0 to 360.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<f64>,
    /// Ground speed in meters per second, 0 or more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
}

impl GeoPosition {
    /// Rejects a position a page could not represent.
    fn validate(&self) -> Result<(), ErrorBody> {
        in_range_f64(self.latitude, -90.0, 90.0, "latitude")?;
        in_range_f64(self.longitude, -180.0, 180.0, "longitude")?;
        in_range_f64(self.accuracy, 0.0, 1.0e9, "accuracy")?;
        if let Some(value) = self.altitude {
            in_range_f64(value, -1.0e5, 1.0e7, "altitude")?;
        }
        if let Some(value) = self.altitude_accuracy {
            in_range_f64(value, 0.0, 1.0e9, "altitude_accuracy")?;
        }
        if let Some(value) = self.heading {
            in_range_f64(value, 0.0, 360.0, "heading")?;
        }
        if let Some(value) = self.speed {
            in_range_f64(value, 0.0, 1.0e6, "speed")?;
        }
        Ok(())
    }
}

/// One history or reload action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavAction {
    Back,
    Forward,
    Reload,
}

/// The load status of one page, as Servo reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadState {
    Started,
    HeadParsed,
    Complete,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyState {
    Down,
    Up,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImeKind {
    Preedit,
    Commit,
    Dismiss,
}

/// Success response bodies: engine host to application.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OkBody {
    Hello {
        protocol: u16,
        host: String,
        pid: u32,
        limits: Limits,
    },
    AttachViewport {
        viewport_id: u32,
        width: u32,
        height: u32,
        scale: f32,
    },
    SetViewport {
        viewport_id: u32,
        width: u32,
        height: u32,
        scale: f32,
    },
    DetachViewport {
        viewport_id: u32,
    },
    InputKey,
    InputIme,
    PageFocus,
    CreateTab {
        tab_id: u64,
    },
    CloseTab {
        tab_id: u64,
    },
    ActivateTab {
        tab_id: u64,
    },
    SetZoom {
        tab_id: u64,
        zoom: f32,
    },
    SetMuted {
        tab_id: u64,
    },
    SetAllMuted {
        muted: bool,
    },
    SetSiteMuted {
        site: String,
        muted: bool,
    },
    Evaluate {
        tab_id: u64,
    },
    PageHtml {
        tab_id: u64,
    },
    Inspect {
        tab_id: u64,
    },
    Repaint {
        tab_id: u64,
    },
    Assets {
        tab_id: u64,
    },
    StartScript {
        tab_id: u64,
    },
    WatchNetwork {
        on: bool,
    },
    Block,
    Navigate {
        tab_id: u64,
    },
    NavigationAction {
        tab_id: u64,
    },
    PermissionDecision {
        request_id: u64,
    },
    ExitFullscreen {
        tab_id: u64,
    },
    ClipboardAnswer {
        request_id: u64,
    },
    GeolocationAnswer {
        request_id: u64,
    },
    GeolocationUpdate {
        watch_id: u64,
    },
    PointerMove {
        tab_id: u64,
    },
    PointerButton {
        tab_id: u64,
    },
    PointerWheel {
        tab_id: u64,
    },
    SetPageVisible {
        visible: bool,
    },
    Ping {
        uptime_ms: u64,
    },
    Shutdown,
}

/// Event bodies: engine host to application, unsolicited.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventBody {
    ViewportReady {
        viewport_id: u32,
        width: u32,
        height: u32,
        scale: f32,
    },
    ViewportLost {
        viewport_id: u32,
        reason: String,
    },
    PageFocusChanged {
        tab_id: u64,
        focused: bool,
    },
    /// The page reported a new URL. The address bar follows this, not the
    /// text the user typed.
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
    /// The first real frame of this tab has been painted.
    FirstFrame {
        tab_id: u64,
    },
    HistoryChanged {
        tab_id: u64,
        can_go_back: bool,
        can_go_forward: bool,
    },
    /// Servo's content process or the page itself failed.
    PageCrashed {
        tab_id: u64,
        reason: String,
    },
    /// G5: a script the app ran in a page threw or failed to run.
    ScriptError {
        tab_id: u64,
        tag: String,
        message: String,
    },
    /// G5.3: a message the page wrote to its console, or a script error that
    /// no handler caught. `level` is `log`, `debug`, `info`, `warn`, `error`,
    /// `trace`, `dir` or `table`.
    Console {
        tab_id: u64,
        level: String,
        message: String,
    },
    /// G5.4: the HTML of a page, for the Elements view.
    Html {
        tab_id: u64,
        html: String,
    },
    /// G5.4: the text one `inspect` script evaluated to. `tag` says what was
    /// asked ('dom' for the element tree, 'style' for one node's styles).
    Inspect {
        tab_id: u64,
        tag: String,
        json: String,
    },
    /// G8.3: the page entered or left fullscreen.
    ///
    /// Servo reports this from its Fullscreen API, after it set
    /// `document.fullscreenElement` and fired `fullscreenchange`, so the window
    /// follows the DOM state and never runs ahead of it.
    Fullscreen {
        tab_id: u64,
        is_fullscreen: bool,
    },
    /// G8.4: the page wants the text of the system clipboard.
    ///
    /// Servo hands the request to the embedder and the page's script thread
    /// waits for the answer, so the host parks it and the app reads the
    /// clipboard. `origin` is the origin of the document that asked.
    /// `user_paste` is true when the read belongs to a paste the browser itself
    /// started (Ctrl+V): the user already pressed the key, so the read is
    /// answered without a permission prompt.
    ClipboardRead {
        tab_id: u64,
        request_id: u64,
        origin: String,
        user_paste: bool,
    },
    /// G8.4: the page put text on the clipboard (a copy, a cut, or
    /// `navigator.clipboard.writeText()`). The app owns the system clipboard.
    ClipboardWrite {
        tab_id: u64,
        text: String,
    },
    /// G8.4: the page cleared the clipboard (`clipboardData` with an empty
    /// list, or a copy event that called `clearData()`).
    ClipboardClear {
        tab_id: u64,
    },
    /// G8.5: the page showed a notification.
    ///
    /// Servo's `Notification` constructor already checked the permission, so
    /// this event only arrives for a page the user allowed. `origin` is the
    /// origin of the document that asked, and the app shows it, so the user
    /// always knows which site spoke.
    Notification {
        tab_id: u64,
        origin: String,
        title: String,
        body: String,
        tag: String,
    },
    /// G8.5: the page asked for one position.
    ///
    /// Servo already obtained the permission before this event. The app asks
    /// the system provider and answers with `geolocation_answer`.
    GeolocationRequest {
        tab_id: u64,
        request_id: u64,
        origin: String,
        high_accuracy: bool,
    },
    /// G8.5: the page started a position watch.
    ///
    /// The watch stays open until `geolocation_watch_stop` or until its tab
    /// goes away. The app sends `geolocation_update` for each new position.
    GeolocationWatchStart {
        tab_id: u64,
        watch_id: u64,
        origin: String,
        high_accuracy: bool,
    },
    /// G8.5: the page cleared a watch, or its document went away.
    GeolocationWatchStop {
        tab_id: u64,
        watch_id: u64,
    },
    /// G8.3: page content asks for a permission the browser owns.
    ///
    /// `origin` is the origin of the requesting document as the engine parsed
    /// it, and `feature` is the name Servo uses in kebab case
    /// (`persistent-storage`, `geolocation`, …). The answer goes back as a
    /// `permission_decision` request with this `request_id`. The page waits for
    /// the answer, so a request the app never answers is denied by the engine.
    Permission {
        tab_id: u64,
        request_id: u64,
        origin: String,
        feature: String,
    },
    /// G8.6: what Servo's network stack saw for one load. `finished` is false
    /// for the event taken when the response headers exist and true for the one
    /// taken after the body, which carries the final abort or error state.
    ///
    /// These headers are browser-internal: the host removes the sensitive ones
    /// before this message is built, so no cookie and no credential travels.
    NetworkResponse {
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
        /// G8 M7: the target of a redirect hop that the stack follows.
        #[serde(default)]
        redirect_url: Option<String>,
        at: u64,
    },
    /// G6: one web request the page started, for the Network view.
    ///
    /// The engine sees it before the network does, so this is the request as
    /// the page made it: method, address, destination and whether it is the
    /// main frame. The answer of the server is not part of it; Servo 0.8
    /// reports a load when it starts, not when it ends.
    Request {
        tab_id: u64,
        /// G8 M7: the same request id the response of this request carries.
        #[serde(default)]
        request_id: String,
        method: String,
        url: String,
        destination: String,
        main_frame: bool,
        redirect: bool,
        #[serde(default)]
        referrer: String,
        /// The headers the page sent, bounded, sorted by name.
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        blocked: bool,
        /// Milliseconds since the Unix epoch, taken when the engine saw the
        /// load. It is the only time the engine can give: Servo 0.8 reports a
        /// load when it starts, never when it ends.
        #[serde(default)]
        at: u64,
    },
    Log {
        level: String,
        message: String,
    },
}

/// A decoded inbound frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request { id: u32, body: Body },
    Response {
        id: u32,
        ok: Option<OkBody>,
        err: Option<ErrorBody>,
    },
    Event { seq: u64, body: EventBody },
}

// ------------------------------------------------------------ field validation

fn byte_cap(value: &str, max: usize, field: &str) -> Result<(), ErrorBody> {
    if value.len() > max {
        return Err(ErrorBody::new(
            code::INVALID_ARGUMENT,
            format!("{field} is {} bytes, limit is {max}", value.len()),
        ));
    }
    Ok(())
}

fn in_range(value: i64, min: i64, max: i64, field: &str) -> Result<(), ErrorBody> {
    if value < min || value > max {
        return Err(ErrorBody::new(
            code::INVALID_ARGUMENT,
            format!("{field} is {value}, allowed {min}..={max}"),
        ));
    }
    Ok(())
}

fn geometry(x: i32, y: i32, width: u32, height: u32, scale: f32) -> Result<(), ErrorBody> {
    in_range(i64::from(x), -32_768, 32_767, "x")?;
    in_range(i64::from(y), -32_768, 32_767, "y")?;
    in_range(i64::from(width), 1, i64::from(MAX_SIZE), "width")?;
    in_range(i64::from(height), 1, i64::from(MAX_SIZE), "height")?;
    if !scale.is_finite() || !(MIN_SCALE..=MAX_SCALE).contains(&scale) {
        return Err(ErrorBody::new(
            code::INVALID_ARGUMENT,
            format!("scale is {scale}, allowed {MIN_SCALE}..={MAX_SCALE}"),
        ));
    }
    Ok(())
}

fn tab_id(value: u64) -> Result<(), ErrorBody> {
    in_range(value as i64, 1, i64::from(u32::MAX), "tab_id")
}

fn is_hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Body {
    /// Checks every field against its cap and range. This runs before the body
    /// is used, never after.
    pub fn validate(&self) -> Result<(), ErrorBody> {
        match self {
            Self::Hello {
                protocol,
                min_protocol,
                token,
                app_version,
            } => {
                if *protocol != PROTOCOL_VERSION || *min_protocol > PROTOCOL_VERSION {
                    return Err(ErrorBody::new(
                        code::UNSUPPORTED_VERSION,
                        format!("protocol {protocol} min {min_protocol}, this is {PROTOCOL_VERSION}"),
                    ));
                }
                if token.len() != 32 || !is_hex(token) {
                    return Err(ErrorBody::new(
                        code::BAD_TOKEN,
                        "token must be 32 hex characters",
                    ));
                }
                byte_cap(app_version, 64, "app_version")
            }
            Self::AttachViewport {
                parent_xid,
                background,
                x,
                y,
                width,
                height,
                scale,
                ..
            } => {
                if *parent_xid == 0 {
                    return Err(ErrorBody::new(
                        code::INVALID_ARGUMENT,
                        "parent_xid is 0",
                    ));
                }
                if *background > 0x00FF_FFFF {
                    return Err(ErrorBody::new(
                        code::INVALID_ARGUMENT,
                        "background is not 0xRRGGBB",
                    ));
                }
                geometry(*x, *y, *width, *height, *scale)
            }
            Self::SetViewport {
                background,
                x,
                y,
                width,
                height,
                scale,
                ..
            } => {
                if *background > 0x00FF_FFFF {
                    return Err(ErrorBody::new(
                        code::INVALID_ARGUMENT,
                        "background is not 0xRRGGBB",
                    ));
                }
                geometry(*x, *y, *width, *height, *scale)
            }
            Self::DetachViewport { .. } => Ok(()),
            Self::SetPageVisible { .. } => Ok(()),
            Self::InputKey {
                tab_id: tab,
                key,
                code,
                modifiers,
                text,
                ..
            } => {
                tab_id(*tab)?;
                if key.is_empty() {
                    return Err(ErrorBody::new(code::INVALID_ARGUMENT, "key is empty"));
                }
                byte_cap(key, MAX_KEY_BYTES, "key")?;
                byte_cap(code, MAX_KEY_BYTES, "code")?;
                in_range(i64::from(*modifiers), 0, 0xFFFF, "modifiers")?;
                if let Some(text) = text {
                    byte_cap(text, MAX_KEY_BYTES, "text")?;
                }
                Ok(())
            }
            Self::InputIme {
                tab_id: tab,
                text,
                cursor,
                ..
            } => {
                tab_id(*tab)?;
                byte_cap(text, MAX_IME_TEXT_BYTES, "text")?;
                in_range(i64::from(*cursor), -1, MAX_IME_TEXT_BYTES as i64, "cursor")
            }
            Self::PageFocus { tab_id: tab, .. } => tab_id(*tab),
            Self::CreateTab { tab_id: tab, url } => {
                tab_id(*tab)?;
                match url {
                    Some(url) => web_url(url),
                    None => Ok(()),
                }
            }
            Self::CloseTab { tab_id: tab } | Self::ActivateTab { tab_id: tab } => tab_id(*tab),
            Self::SetZoom { tab_id: tab, zoom } => {
                tab_id(*tab)?;
                if !zoom.is_finite() {
                    return Err(ErrorBody::new(code::INVALID_ARGUMENT, "zoom is not finite"));
                }
                let percent = (zoom * 100.0).round() as i64;
                in_range(
                    percent,
                    (MIN_ZOOM * 100.0) as i64,
                    (MAX_ZOOM * 100.0) as i64,
                    "zoom",
                )
            }
            Self::SetMuted { tab_id: tab, .. } => tab_id(*tab),
            Self::SetAllMuted { .. } => Ok(()),
            Self::SetSiteMuted { site, .. } => {
                byte_cap(site, MAX_URL_BYTES, "site")?;
                if site.trim().is_empty() {
                    return Err(ErrorBody::new(
                        code::INVALID_ARGUMENT,
                        "site is empty",
                    ));
                }
                Ok(())
            }
            Self::Evaluate {
                tab_id: tab,
                script,
                tag,
                world,
            } => {
                tab_id(*tab)?;
                byte_cap(script, MAX_SCRIPT_BYTES, "script")?;
                byte_cap(tag, MAX_KEY_BYTES, "tag")?;
                if let Some(world) = world {
                    byte_cap(world, MAX_KEY_BYTES, "world")?;
                }
                Ok(())
            }
            Self::PageHtml { tab_id: tab } => tab_id(*tab),
            Self::Inspect {
                tab_id: tab,
                script,
                tag,
                world,
                all_frames: _,
                frame_ids,
            } => {
                tab_id(*tab)?;
                byte_cap(script, MAX_SCRIPT_BYTES, "script")?;
                byte_cap(tag, MAX_KEY_BYTES, "tag")?;
                if let Some(world) = world {
                    byte_cap(world, MAX_KEY_BYTES, "world")?;
                }
                if frame_ids.len() > 128 {
                    return Err(ErrorBody::new(
                        code::INVALID_ARGUMENT,
                        "too many frame ids",
                    ));
                }
                Ok(())
            }
            Self::Repaint { tab_id: tab } => tab_id(*tab),
            Self::StartScript { tab_id: tab, script } => {
                tab_id(*tab)?;
                // One extension document is a page; a script of a few hundred
                // thousand characters is already far more than a binding needs.
                byte_cap(script, 4 * 1024 * 1024, "script")
            }
            Self::Assets {
                tab_id: tab,
                token,
                directory,
                files,
            } => {
                tab_id(*tab)?;
                if token.len() != 32 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(ErrorBody::new(
                        code::INVALID_ARGUMENT,
                        "token must be 32 hex characters",
                    ));
                }
                byte_cap(directory, MAX_URL_BYTES, "directory")?;
                if files.len() > 256 {
                    return Err(ErrorBody::new(
                        code::INVALID_ARGUMENT,
                        "files has more than 256 entries",
                    ));
                }
                for file in files {
                    byte_cap(file, MAX_URL_BYTES, "file")?;
                }
                Ok(())
            }
            Self::WatchNetwork { .. } => Ok(()),
            Self::Block { patterns } => {
                if patterns.len() > 512 {
                    return Err(ErrorBody::new(
                        code::INVALID_ARGUMENT,
                        "more than 512 block rules",
                    ));
                }
                for pattern in patterns {
                    byte_cap(pattern, MAX_KEY_BYTES, "pattern")?;
                }
                Ok(())
            }
            Self::Navigate { tab_id: tab, url } => {
                tab_id(*tab)?;
                web_url(url)
            }
            Self::NavigationAction { tab_id: tab, .. } => tab_id(*tab),
            Self::PermissionDecision { request_id, .. } => {
                in_range(*request_id as i64, 1, i64::from(u32::MAX), "request_id")
            }
            Self::ExitFullscreen { tab_id: tab } => tab_id(*tab),
            Self::ClipboardAnswer { request_id, text } => {
                in_range(*request_id as i64, 1, i64::from(u32::MAX), "request_id")?;
                if let Some(text) = text {
                    byte_cap(text, MAX_CLIPBOARD_BYTES + 4, "text")?;
                }
                Ok(())
            }
            Self::GeolocationAnswer { request_id, position } => {
                in_range(*request_id as i64, 1, i64::from(u32::MAX), "request_id")?;
                match position {
                    Some(position) => position.validate(),
                    None => Ok(()),
                }
            }
            Self::GeolocationUpdate { watch_id, position } => {
                in_range(*watch_id as i64, 1, i64::from(u32::MAX), "watch_id")?;
                match position {
                    Some(position) => position.validate(),
                    None => Ok(()),
                }
            }
            Self::PointerMove { tab_id: tab, x, y } => {
                tab_id(*tab)?;
                point(*x, *y)
            }
            Self::PointerButton {
                tab_id: tab,
                button,
                x,
                y,
                ..
            } => {
                tab_id(*tab)?;
                in_range(i64::from(*button), 1, 32, "button")?;
                point(*x, *y)
            }
            Self::PointerWheel {
                tab_id: tab,
                x,
                y,
                delta_x,
                delta_y,
                ..
            } => {
                tab_id(*tab)?;
                point(*x, *y)?;
                finite(*delta_x, "delta_x")?;
                finite(*delta_y, "delta_y")
            }
            Self::Ping => Ok(()),
            Self::Shutdown { reason } => byte_cap(reason, MAX_REASON_BYTES, "reason"),
        }
    }
}

/// A finite coordinate inside the viewport cap.
fn point(x: f64, y: f64) -> Result<(), ErrorBody> {
    for (value, field) in [(x, "x"), (y, "y")] {
        if !value.is_finite() || value < 0.0 || value > f64::from(MAX_SIZE) {
            return Err(ErrorBody::new(
                code::INVALID_ARGUMENT,
                format!("{field} is outside the viewport"),
            ));
        }
    }
    Ok(())
}

/// A finite number inside a closed range.
fn in_range_f64(value: f64, low: f64, high: f64, field: &str) -> Result<(), ErrorBody> {
    if !value.is_finite() || value < low || value > high {
        return Err(ErrorBody::new(
            code::INVALID_ARGUMENT,
            format!("{field} is outside {low}..={high}"),
        ));
    }
    Ok(())
}

/// A number that is finite.
fn finite(value: f64, field: &str) -> Result<(), ErrorBody> {
    if !value.is_finite() {
        return Err(ErrorBody::new(
            code::INVALID_ARGUMENT,
            format!("{field} must be finite"),
        ));
    }
    Ok(())
}

/// A URL the engine may load: `http`, `https` or `about`, within the cap.
fn web_url(url: &str) -> Result<(), ErrorBody> {
    byte_cap(url, MAX_URL_BYTES, "url")?;
    let parsed = url::Url::parse(url)
        .map_err(|error| ErrorBody::new(code::INVALID_ARGUMENT, format!("url: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https" | "about") {
        return Err(ErrorBody::new(
            code::INVALID_ARGUMENT,
            format!("scheme {} is not allowed", parsed.scheme()),
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------ framing

/// Why a frame could not be read.
#[derive(Debug)]
pub enum FrameError {
    /// The peer closed the connection between frames.
    Closed,
    /// The payload length is outside 2..=65536. The body was not read.
    LimitExceeded { length: usize },
    /// The read failed.
    Io(io::Error),
    /// The payload is not a valid envelope or body.
    Protocol(ErrorBody),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => write!(formatter, "peer closed the connection"),
            Self::LimitExceeded { length } => {
                write!(formatter, "frame length {length} is outside the limit")
            }
            Self::Io(error) => write!(formatter, "socket error: {error}"),
            Self::Protocol(error) => write!(formatter, "{}: {}", error.code, error.message),
        }
    }
}

impl std::error::Error for FrameError {}

/// Writes one frame: 4-byte big-endian length, then the JSON payload.
pub fn write_frame(writer: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame is above the limit",
        ));
    }
    writer.write_all(&(payload.len() as u32).to_be_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

/// Reads one frame payload. The length is checked before the buffer is sized.
pub fn read_frame(reader: &mut impl Read) -> Result<Vec<u8>, FrameError> {
    let mut prefix = [0u8; 4];
    match read_exact(reader, &mut prefix) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Err(FrameError::Closed),
        Err(error) => return Err(FrameError::Io(error)),
    }

    let length = u32::from_be_bytes(prefix) as usize;
    if !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&length) {
        return Err(FrameError::LimitExceeded { length });
    }

    let mut payload = vec![0u8; length];
    read_exact(reader, &mut payload).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            FrameError::Closed
        } else {
            FrameError::Io(error)
        }
    })?;
    Ok(payload)
}

fn read_exact(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "fewer bytes than the frame length",
                ));
            }
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- encoding

fn envelope(kind: &str, id: Option<u32>, seq: Option<u64>, extra: &str) -> Vec<u8> {
    let mut object = json!({"v": PROTOCOL_VERSION, "kind": kind});
    if let Some(id) = id {
        object["id"] = json!(id);
    }
    if let Some(seq) = seq {
        object["seq"] = json!(seq);
    }
    let mut text = object.to_string();
    // `extra` is a complete JSON object body such as `"body":{...}`.
    text.pop();
    text.push(',');
    text.push_str(extra);
    text.push('}');
    text.into_bytes()
}

pub fn request_payload(id: u32, body: &Body) -> Vec<u8> {
    let body = serde_json::to_string(body).expect("body serialises");
    envelope("request", Some(id), None, &format!("\"body\":{body}"))
}

pub fn response_ok_payload(id: u32, body: &OkBody) -> Vec<u8> {
    let body = serde_json::to_string(body).expect("body serialises");
    envelope("response", Some(id), None, &format!("\"ok\":{body}"))
}

pub fn response_err_payload(id: u32, error: &ErrorBody) -> Vec<u8> {
    let body = serde_json::to_string(error).expect("error serialises");
    envelope("response", Some(id), None, &format!("\"err\":{body}"))
}

pub fn event_payload(seq: u64, body: &EventBody) -> Vec<u8> {
    let body = serde_json::to_string(body).expect("body serialises");
    envelope("event", None, Some(seq), &format!("\"body\":{body}"))
}

/// Parses a payload into an [`Incoming`] frame.
pub fn decode(payload: &[u8]) -> Result<Incoming, FrameError> {
    let value: Value = serde_json::from_slice(payload)
        .map_err(|error| FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, error.to_string())))?;

    let version = value
        .get("v")
        .and_then(Value::as_u64)
        .ok_or_else(|| FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, "no v field")))?;
    if version != u64::from(PROTOCOL_VERSION) {
        return Err(FrameError::Protocol(ErrorBody::new(
            code::UNSUPPORTED_VERSION,
            format!("protocol {version}, this is {PROTOCOL_VERSION}"),
        )));
    }

    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, "no kind")))?;

    match kind {
        "request" => {
            let id = value
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, "no id")))?;
            let body = value.get("body").cloned().ok_or_else(|| {
                FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, "no body"))
            })?;
            let body = decode_body(body)?;
            body.validate().map_err(FrameError::Protocol)?;
            Ok(Incoming::Request {
                id: id as u32,
                body,
            })
        }
        "response" => {
            let id = value
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, "no id")))?;
            let ok = value.get("ok").cloned();
            let err = value.get("err").cloned();
            match (ok, err) {
                (Some(ok), None) => Ok(Incoming::Response {
                    id: id as u32,
                    ok: Some(serde_json::from_value(ok).map_err(|error| {
                        FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, error.to_string()))
                    })?),
                    err: None,
                }),
                (None, Some(err)) => Ok(Incoming::Response {
                    id: id as u32,
                    ok: None,
                    err: Some(serde_json::from_value(err).map_err(|error| {
                        FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, error.to_string()))
                    })?),
                }),
                _ => Err(FrameError::Protocol(ErrorBody::new(
                    code::INVALID_JSON,
                    "a response needs exactly one of ok and err",
                ))),
            }
        }
        "event" => {
            let seq = value
                .get("seq")
                .and_then(Value::as_u64)
                .ok_or_else(|| FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, "no seq")))?;
            let body = value.get("body").cloned().ok_or_else(|| {
                FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, "no body"))
            })?;
            let body: EventBody = serde_json::from_value(body).map_err(|error| {
                FrameError::Protocol(ErrorBody::new(code::INVALID_JSON, error.to_string()))
            })?;
            Ok(Incoming::Event { seq, body })
        }
        other => Err(FrameError::Protocol(ErrorBody::new(
            code::INVALID_JSON,
            format!("unknown kind {other}"),
        ))),
    }
}

/// Known request types. An unknown type is `unsupported`, not a guess.
const REQUEST_TYPES: [&str; 28] = [
    "hello",
    "attach_viewport",
    "set_viewport",
    "detach_viewport",
    "input_key",
    "input_ime",
    "page_focus",
    "create_tab",
    "close_tab",
    "activate_tab",
    "set_zoom",
    "set_muted",
    "set_all_muted",
    "set_site_muted",
    "evaluate",
    "navigate",
    "navigation_action",
    "permission_decision",
    "exit_fullscreen",
    "clipboard_answer",
    "geolocation_answer",
    "geolocation_update",
    "pointer_move",
    "pointer_button",
    "pointer_wheel",
    "set_page_visible",
    "ping",
    "shutdown",
];

fn decode_body(value: Value) -> Result<Body, FrameError> {
    serde_json::from_value(value.clone()).map_err(|error| {
        let name = value.get("type").and_then(Value::as_str).unwrap_or("");
        let error = if REQUEST_TYPES.contains(&name) {
            ErrorBody::new(code::INVALID_JSON, error.to_string())
        } else {
            ErrorBody::new(code::UNKNOWN_TYPE, format!("unknown request type {name}"))
        };
        FrameError::Protocol(error)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn hello() -> Body {
        Body::Hello {
            protocol: PROTOCOL_VERSION,
            min_protocol: PROTOCOL_VERSION,
            token: "0123456789abcdef0123456789abcdef".into(),
            app_version: "0.0.1".into(),
        }
    }

    fn attach() -> Body {
        Body::AttachViewport {
            viewport_id: 1,
            parent_xid: 0x5000004,
            x: 0,
            y: 124,
            width: 1280,
            height: 674,
            scale: 1.0,
            background: 0x0A0C10,
        }
    }

    fn roundtrip(body: Body) {
        let payload = request_payload(7, &body);
        let decoded = decode(&payload).expect("request decodes");
        assert_eq!(decoded, Incoming::Request { id: 7, body });
    }

    #[test]
    fn requests_roundtrip() {
        roundtrip(hello());
        roundtrip(attach());
        roundtrip(Body::SetViewport {
            viewport_id: 1,
            x: 0,
            y: 92,
            width: 1280,
            height: 728,
            scale: 2.0,
            background: 0xFFFFFF,
        });
        roundtrip(Body::DetachViewport { viewport_id: 1 });
        roundtrip(Body::StartScript {
            tab_id: 7,
            script: "window.chrome = {};".to_string(),
        });
        roundtrip(Body::SetZoom {
            tab_id: 1,
            zoom: 1.25,
        });
        roundtrip(Body::SetMuted {
            tab_id: 1,
            muted: true,
        });
        roundtrip(Body::SetAllMuted { muted: true });
        roundtrip(Body::SetSiteMuted {
            site: "https://example.com".into(),
            muted: true,
        });
        roundtrip(Body::InputKey {
            tab_id: 1,
            state: KeyState::Down,
            key: "t".into(),
            code: "Unidentified".into(),
            modifiers: 2,
            repeat: false,
            text: Some("t".into()),
        });
        roundtrip(Body::InputIme {
            tab_id: 1,
            kind: ImeKind::Commit,
            text: "é".into(),
            cursor: 1,
        });
        roundtrip(Body::PageFocus {
            tab_id: 1,
            focused: true,
        });
        roundtrip(Body::SetPageVisible { visible: false });
        roundtrip(Body::Ping);
        roundtrip(Body::Shutdown {
            reason: "window closed".into(),
        });
    }

    #[test]
    fn navigation_and_tab_requests_roundtrip() {
        roundtrip(Body::CreateTab {
            tab_id: 3,
            url: None,
        });
        roundtrip(Body::CreateTab {
            tab_id: 4,
            url: Some("https://example.com/".into()),
        });
        roundtrip(Body::CloseTab { tab_id: 3 });
        roundtrip(Body::ActivateTab { tab_id: 3 });
        roundtrip(Body::Navigate {
            tab_id: 3,
            url: "https://example.com/".into(),
        });
        for action in [NavAction::Back, NavAction::Forward, NavAction::Reload] {
            roundtrip(Body::NavigationAction { tab_id: 1, action });
        }
        roundtrip(Body::PermissionDecision {
            request_id: 9,
            allow: true,
        });
        roundtrip(Body::ExitFullscreen { tab_id: 1 });
        roundtrip(Body::ClipboardAnswer {
            request_id: 4,
            text: Some("copied".into()),
        });
        roundtrip(Body::ClipboardAnswer {
            request_id: 4,
            text: None,
        });
        roundtrip(Body::PointerMove {
            tab_id: 1,
            x: 10.0,
            y: 20.0,
        });
        roundtrip(Body::PointerButton {
            tab_id: 1,
            button: 1,
            pressed: true,
            x: 10.0,
            y: 20.0,
        });
        roundtrip(Body::PointerWheel {
            tab_id: 1,
            x: 10.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: -76.0,
            lines: true,
        });
    }

    #[test]
    fn pointer_input_is_bounded() {
        let bad = [
            Body::PointerMove {
                tab_id: 1,
                x: f64::NAN,
                y: 0.0,
            },
            Body::PointerMove {
                tab_id: 1,
                x: -1.0,
                y: 0.0,
            },
            Body::PointerButton {
                tab_id: 1,
                button: 0,
                pressed: true,
                x: 0.0,
                y: 0.0,
            },
            Body::PointerWheel {
                tab_id: 1,
                x: 0.0,
                y: 0.0,
                delta_x: 0.0,
                delta_y: f64::INFINITY,
                lines: false,
            },
        ];
        for body in bad {
            let payload = request_payload(1, &body);
            assert!(decode(&payload).is_err(), "{body:?} must be rejected");
        }
    }

    #[test]
    fn a_bad_navigation_url_is_rejected_before_it_reaches_the_engine() {
        let long = format!("https://example.com/{}", "a".repeat(4096));
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "not a url",
            "",
            long.as_str(),
        ] {
            let payload = request_payload(1, &Body::Navigate {
                tab_id: 1,
                url: url.into(),
            });
            assert!(decode(&payload).is_err(), "{url:?} must be rejected");
        }

        for url in ["https://example.com/", "http://localhost:8000/", "about:blank"] {
            let payload = request_payload(1, &Body::Navigate {
                tab_id: 1,
                url: url.into(),
            });
            assert!(decode(&payload).is_ok(), "{url:?} must be accepted");
        }
    }

    #[test]
    fn a_create_tab_url_is_checked_like_a_navigation() {
        let bad = request_payload(1, &Body::CreateTab {
            tab_id: 1,
            url: Some("file:///etc/passwd".into()),
        });
        assert!(decode(&bad).is_err());

        let old_client = request_payload(1, &Body::CreateTab { tab_id: 1, url: None });
        assert!(decode(&old_client).is_ok());
    }

    #[test]
    fn evaluate_worlds_roundtrip_and_are_bounded() {
        for world in [None, Some("ext-a".to_string())] {
            roundtrip(Body::Evaluate {
                tab_id: 1,
                script: "window.x = 1;".into(),
                tag: "ext:ext-a".into(),
                world,
            });
        }
        let too_long = request_payload(
            1,
            &Body::Evaluate {
                tab_id: 1,
                script: "1".into(),
                tag: "tag".into(),
                world: Some("w".repeat(MAX_KEY_BYTES + 1)),
            },
        );
        assert!(decode(&too_long).is_err(), "a long world name must be rejected");
    }

    #[test]
    fn a_zero_tab_id_is_rejected() {
        let payload = request_payload(1, &Body::CreateTab { tab_id: 0, url: None });
        assert!(decode(&payload).is_err());
    }

    #[test]
    fn page_events_roundtrip() {
        for body in [
            EventBody::UrlChanged {
                tab_id: 2,
                url: "https://example.com/".into(),
            },
            EventBody::TitleChanged {
                tab_id: 2,
                title: Some("Example Domain".into()),
            },
            EventBody::TitleChanged {
                tab_id: 2,
                title: None,
            },
            EventBody::LoadStatus {
                tab_id: 2,
                status: LoadState::Complete,
            },
            EventBody::FirstFrame { tab_id: 2 },
            EventBody::HistoryChanged {
                tab_id: 2,
                can_go_back: true,
                can_go_forward: false,
            },
            EventBody::PageCrashed {
                tab_id: 2,
                reason: "bad message".into(),
            },
        ] {
            let payload = event_payload(3, &body);
            assert_eq!(
                decode(&payload).expect("event decodes"),
                Incoming::Event { seq: 3, body }
            );
        }
    }

    #[test]
    fn responses_and_events_roundtrip() {
        let payload = response_ok_payload(
            3,
            &OkBody::Hello {
                protocol: PROTOCOL_VERSION,
                host: "foxium-host".into(),
                pid: 42,
                limits: Limits::default(),
            },
        );
        assert!(matches!(
            decode(&payload).expect("response decodes"),
            Incoming::Response { id: 3, ok: Some(OkBody::Hello { pid: 42, .. }), .. }
        ));

        let payload = response_err_payload(4, &ErrorBody::new(code::INVALID_ARGUMENT, "bad"));
        assert!(matches!(
            decode(&payload).expect("error decodes"),
            Incoming::Response { id: 4, err: Some(..), .. }
        ));

        let payload = event_payload(
            9,
            &EventBody::ViewportReady {
                viewport_id: 1,
                width: 1280,
                height: 674,
                scale: 1.0,
            },
        );
        assert!(matches!(
            decode(&payload).expect("event decodes"),
            Incoming::Event { seq: 9, .. }
        ));
    }

    /// G5.4: a finished load asks for a paint, and that request carries no
    /// size. A size at that moment cleared the engine window, and search
    /// engines stayed white until the user reloaded.
    #[test]
    fn a_repaint_is_a_request_without_a_size() {
        roundtrip(Body::Repaint { tab_id: 2 });
        let payload = request_payload(1, &Body::Repaint { tab_id: 2 });
        let text = String::from_utf8_lossy(&payload);
        for field in ["width", "height", "x_child", "scale", "background"] {
            assert!(!text.contains(field), "a repaint must not send {field}: {text}");
        }

        let answer = response_ok_payload(5, &OkBody::Repaint { tab_id: 2 });
        assert!(matches!(
            decode(&answer).expect("answer decodes"),
            Incoming::Response { id: 5, ok: Some(OkBody::Repaint { tab_id: 2 }), .. }
        ));
    }

    #[test]
    fn frame_roundtrip_keeps_the_payload() {
        let payload = request_payload(1, &Body::Ping);
        let mut buffer = Vec::new();
        write_frame(&mut buffer, &payload).expect("frame writes");
        assert_eq!(&buffer[..4], &(payload.len() as u32).to_be_bytes());
        let read = read_frame(&mut Cursor::new(buffer)).expect("frame reads");
        assert_eq!(read, payload);
    }

    #[test]
    fn an_oversized_prefix_is_rejected_before_reading_the_body() {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&70_000u32.to_be_bytes());
        buffer.extend_from_slice(b"{}");
        match read_frame(&mut Cursor::new(buffer)) {
            Err(FrameError::LimitExceeded { length }) => assert_eq!(length, 70_000),
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
    }

    #[test]
    fn a_zero_length_prefix_is_rejected() {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&0u32.to_be_bytes());
        assert!(matches!(
            read_frame(&mut Cursor::new(buffer)),
            Err(FrameError::LimitExceeded { length: 0 })
        ));
    }

    #[test]
    fn a_short_body_is_a_closed_connection() {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&100u32.to_be_bytes());
        buffer.extend_from_slice(b"{}");
        assert!(matches!(
            read_frame(&mut Cursor::new(buffer)),
            Err(FrameError::Closed)
        ));
    }

    #[test]
    fn a_wrong_version_is_rejected() {
        let payload = br#"{"v":99,"kind":"request","id":1,"body":{"type":"ping"}}"#;
        match decode(payload) {
            Err(FrameError::Protocol(error)) => assert_eq!(error.code, code::UNSUPPORTED_VERSION),
            other => panic!("expected unsupported_version, got {other:?}"),
        }
    }

    #[test]
    fn an_unknown_request_type_is_unsupported_not_a_panic() {
        let payload = request_payload(1, &Body::Ping);
        let mut value: Value = serde_json::from_slice(&payload).expect("json");
        value["body"] = json!({"type": "evaluate_javascript", "code": "1+1"});
        match decode(value.to_string().as_bytes()) {
            Err(FrameError::Protocol(error)) => assert_eq!(error.code, code::UNKNOWN_TYPE),
            other => panic!("expected unknown_type, got {other:?}"),
        }
    }

    #[test]
    fn malformed_json_is_reported() {
        match decode(b"not json") {
            Err(FrameError::Protocol(error)) => assert_eq!(error.code, code::INVALID_JSON),
            other => panic!("expected invalid_json, got {other:?}"),
        }
    }

    #[test]
    fn a_trailing_byte_is_reported() {
        let payload = b"{\"v\":2,\"kind\":\"request\",\"id\":1,\"body\":{\"type\":\"ping\"}} x";
        assert!(matches!(decode(payload), Err(FrameError::Protocol(_))));
    }

    #[test]
    fn frame_evaluation_fields_are_validated_and_roundtrip() {
        let body = Body::Inspect {
            tab_id: 1,
            script: "1".into(),
            tag: "frameq:1:0:1:DocumentStart".into(),
            world: Some("0123456789abcdef0123456789abcdef".into()),
            all_frames: true,
            frame_ids: vec![0, 3],
        };
        assert!(body.validate().is_ok());
        let payload = request_payload(1, &body);
        match decode(&payload) {
            Ok(Incoming::Request { body, .. }) => match body {
                Body::Inspect {
                    world,
                    all_frames,
                    frame_ids,
                    ..
                } => {
                    assert_eq!(
                        world.as_deref(),
                        Some("0123456789abcdef0123456789abcdef")
                    );
                    assert!(all_frames);
                    assert_eq!(frame_ids, vec![0, 3]);
                }
                other => panic!("unexpected body {other:?}"),
            },
            other => panic!("expected an inspect request, got {other:?}"),
        }
        // An old peer without the new fields still decodes as the top frame.
        let old = br#"{"v":2,"kind":"request","id":1,"body":{"type":"inspect","tab_id":1,"script":"1","tag":"dom"}}"#;
        match decode(old) {
            Ok(Incoming::Request { body, .. }) => match body {
                Body::Inspect {
                    world,
                    all_frames,
                    frame_ids,
                    ..
                } => {
                    assert!(world.is_none() && !all_frames && frame_ids.is_empty());
                }
                other => panic!("unexpected body {other:?}"),
            },
            other => panic!("expected an inspect request, got {other:?}"),
        }
        let too_many = Body::Inspect {
            tab_id: 1,
            script: "1".into(),
            tag: "x".into(),
            world: None,
            all_frames: false,
            frame_ids: (0..129).collect(),
        };
        assert!(too_many.validate().is_err());
    }

    #[test]
    fn geometry_bounds_are_enforced() {
        let mut body = attach();
        if let Body::AttachViewport {
            width, height, scale, parent_xid, ..
        } = &mut body
        {
            *width = 0;
            *height = 600;
            *scale = 1.0;
            *parent_xid = 1;
        }
        assert!(body.validate().is_err());

        let mut body = attach();
        if let Body::SetViewport { scale, .. } = &mut body {
            *scale = 9.0;
        } else {
            body = Body::SetViewport {
                viewport_id: 1,
                x: 0,
                y: 0,
                width: 100,
                height: 100,
                scale: 9.0,
                background: 0,
            };
        }
        assert!(body.validate().is_err());

        let mut body = attach();
        if let Body::AttachViewport { parent_xid, .. } = &mut body {
            *parent_xid = 0;
        }
        assert_eq!(
            body.validate().expect_err("xid 0").code,
            code::INVALID_ARGUMENT
        );
    }

    #[test]
    fn a_bad_token_is_rejected() {
        let mut body = hello();
        if let Body::Hello { token, .. } = &mut body {
            *token = "short".into();
        }
        assert_eq!(body.validate().expect_err("token").code, code::BAD_TOKEN);
    }

    #[test]
    fn an_older_version_is_rejected() {
        let mut body = hello();
        if let Body::Hello {
            protocol,
            min_protocol,
            ..
        } = &mut body
        {
            *protocol = 1;
            *min_protocol = 1;
        }
        assert_eq!(
            body.validate().expect_err("version").code,
            code::UNSUPPORTED_VERSION
        );
    }

    #[test]
    fn text_caps_are_enforced() {
        let body = Body::InputKey {
            tab_id: 1,
            state: KeyState::Down,
            key: "a".into(),
            code: "Unidentified".into(),
            modifiers: 0,
            repeat: false,
            text: Some("x".repeat(MAX_KEY_BYTES + 1)),
        };
        assert_eq!(
            body.validate().expect_err("text").code,
            code::INVALID_ARGUMENT
        );

        let body = Body::Shutdown {
            reason: "x".repeat(MAX_REASON_BYTES + 1),
        };
        assert!(body.validate().is_err());
    }
}
