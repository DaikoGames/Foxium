//! Servo inside the engine host.
//!
//! One [`Servo`] and one [`WindowRenderingContext`] belong to the host window.
//! Each tab gets its own [`WebView`] on that context; only the active tab is
//! shown, so every tab keeps its own history, URL and page state.
//!
//! Painting is frame driven: `notify_new_frame_ready` wakes the winit loop, the
//! loop paints the active view and presents the context.
//!
//! Everything here runs on the winit thread. The only crossing is
//! [`EventLoopProxy`], which is `Send`, so the delegate can report a page event
//! without touching the window.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use euclid::Scale;
use servo::{
    ClipboardDelegate, StringRequest, Code, WebResourceLoad, WebResourceResponse, ConsoleLogLevel, DevicePoint, InputEvent, JSValue, Key, KeyboardEvent, LoadStatus, Location,
    MediaSessionEvent, Modifiers, MouseButton, MouseButtonAction, MouseButtonEvent, MouseMoveEvent,
    NamedKey, NavigationRequest, Opts, RenderingContext, Servo, ServoBuilder, WebView, WebViewBuilder,
    WebViewDelegate, WheelDelta, WheelEvent, WheelMode, WindowRenderingContext,
};
use url::Url;
use winit::dpi::PhysicalSize;
use winit::event_loop::EventLoopProxy;
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use super::{Command, PageEvent};
use crate::assets::Assets;
use crate::protocol::{LoadState, NavAction};

/// Foxium: isolated-world id that makes the script thread mute or unmute the
/// media of the top frame and its same-origin child frames.
const AUDIO_MUTE_WORLD: u32 = 0x8000_0001;

/// URL of a tab before it loads anything.
const BLANK: &str = "about:blank";

/// Milliseconds since the Unix epoch, for the bridge throttle.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// When the last page of a tab finished loading.
static LAST_LOAD: AtomicU64 = AtomicU64::new(0);

/// The id of the next permission prompt. One number for the whole process, so
/// an answer can never reach the wrong waiting page.
static PERMISSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// One permission prompt the page is waiting for.
///
/// The request is kept on the embedder thread that Servo called us on, because
/// the answer has to go back through the same object. A thread-local keeps the
/// type out of any `Send` requirement: the winit loop, the delegate and the
/// answer all run on this one thread.
struct PendingPermission {
    tab_id: u64,
    request: servo::PermissionRequest,
}

thread_local! {
    static PENDING_PERMISSIONS: std::cell::RefCell<HashMap<u64, PendingPermission>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Answers one waiting permission prompt. Servo's script thread is blocked on
/// this answer, so it also ends that block.
pub fn answer_permission(request_id: u64, allow: bool) -> Result<(), String> {
    let pending = PENDING_PERMISSIONS.with(|slot| slot.borrow_mut().remove(&request_id));
    let Some(pending) = pending else {
        return Err(format!("no permission request {request_id} is waiting"));
    };
    if allow {
        pending.request.allow();
    } else {
        pending.request.deny();
    }
    tracing::info!(
        request_id,
        tab_id = pending.tab_id,
        allow,
        "permission answered"
    );
    Ok(())
}

/// Denies every prompt of a tab that is gone. Dropping the request sends
/// Servo's default answer, so the page learns a definite no instead of hanging.
fn forget_permissions_of(tab_id: u64) {
    PENDING_PERMISSIONS.with(|slot| {
        let mut pending = slot.borrow_mut();
        let gone: Vec<u64> = pending
            .iter()
            .filter(|(_, entry)| entry.tab_id == tab_id)
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            pending.remove(&id);
        }
    });
}

/// The id of the next clipboard read. One number for the whole process, so an
/// answer can never reach the wrong waiting page.
static CLIPBOARD_SEQ: AtomicU64 = AtomicU64::new(1);

/// One clipboard read the page is waiting for.
///
/// Servo hands the read to the embedder and the page's script thread waits for
/// the answer (`GenericCallback::new_blocking` for a paste), so the request is
/// parked here and the host loop stays free. The app's answer arrives through
/// that loop; blocking it would deadlock the browser.
struct PendingClipboard {
    tab_id: u64,
    request: StringRequest,
}

thread_local! {
    static PENDING_CLIPBOARD: std::cell::RefCell<HashMap<u64, PendingClipboard>> =
        std::cell::RefCell::new(HashMap::new());
    /// The tabs whose next clipboard read belongs to a paste the browser itself
    /// started. A user who pressed Ctrl+V must never see a prompt.
    static PASTE_EXPECTED: std::cell::RefCell<std::collections::HashSet<u64>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Answers one waiting clipboard read. `text` is `None` when the browser refused
/// it or the app could not answer; the page's promise then rejects.
pub fn answer_clipboard(request_id: u64, text: Option<String>) -> Result<(), String> {
    let pending = PENDING_CLIPBOARD.with(|slot| slot.borrow_mut().remove(&request_id));
    let Some(pending) = pending else {
        return Err(format!("no clipboard read {request_id} is waiting"));
    };
    match text {
        Some(text) => {
            let len = text.chars().count();
            pending.request.success(text);
            tracing::info!(
                request_id,
                tab_id = pending.tab_id,
                chars = len,
                "clipboard read answered"
            );
        }
        None => {
            pending
                .request
                .failure("the browser refused this clipboard read".into());
            tracing::info!(
                request_id,
                tab_id = pending.tab_id,
                "clipboard read refused"
            );
        }
    }
    Ok(())
}

/// Denies every read of a tab that is gone. Its pages cannot run any more, so
/// the answer only releases the wait; nothing is exposed.
fn forget_clipboard_of(tab_id: u64) {
    PENDING_CLIPBOARD.with(|slot| {
        let mut pending = slot.borrow_mut();
        let gone: Vec<u64> = pending
            .iter()
            .filter(|(_, entry)| entry.tab_id == tab_id)
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            if let Some(entry) = pending.remove(&id) {
                entry.request.failure("the tab was closed".into());
            }
        }
    });
    PASTE_EXPECTED.with(|slot| {
        slot.borrow_mut().remove(&tab_id);
    });
}

/// The id of the next geolocation request or watch. One number for the whole
/// process, so an answer can never reach the wrong page.
static GEO_SEQ: AtomicU64 = AtomicU64::new(1);

/// One position request the page is waiting for.
///
/// Servo hands the request to the embedder and the page's script thread waits
/// for the answer, so the request is parked here and the host loop stays free.
/// The app's answer arrives through that loop; blocking it would deadlock the
/// browser.
struct PendingGeoRequest {
    tab_id: u64,
    request: servo::PositionRequest,
}

/// One running position watch.
///
/// A watch is not a request: the page keeps listening until it calls
/// `clearWatch()` or its document goes away, so the object stays here and each
/// update is delivered to it.
struct PendingGeoWatch {
    tab_id: u64,
    watch: servo::PositionWatch,
}

thread_local! {
    static PENDING_GEO: std::cell::RefCell<HashMap<u64, PendingGeoRequest>> =
        std::cell::RefCell::new(HashMap::new());
    static GEO_WATCHES: std::cell::RefCell<HashMap<u64, PendingGeoWatch>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Answers one waiting position request. `position` is `None` when no provider
/// could give one; the page then gets `POSITION_UNAVAILABLE`.
pub fn answer_geolocation(
    request_id: u64,
    position: Option<crate::protocol::GeoPosition>,
) -> Result<(), String> {
    let pending = PENDING_GEO.with(|slot| slot.borrow_mut().remove(&request_id));
    let Some(pending) = pending else {
        return Err(format!("no geolocation request {request_id} is waiting"));
    };
    match position {
        Some(position) => {
            pending.request.success(to_position_data(position));
            tracing::info!(
                request_id,
                tab_id = pending.tab_id,
                "geolocation request answered"
            );
        }
        None => {
            pending.request.failure(servo::GeolocationError::position_unavailable(
                "No location provider could give a position.",
            ));
            tracing::info!(
                request_id,
                tab_id = pending.tab_id,
                "geolocation request has no position"
            );
        }
    }
    Ok(())
}

/// Delivers one update to a running watch. `position` is `None` for a provider
/// error; the watch keeps running, as the specification requires.
pub fn geolocation_update(
    watch_id: u64,
    position: Option<crate::protocol::GeoPosition>,
) -> Result<(), String> {
    GEO_WATCHES.with(|slot| {
        let watches = slot.borrow();
        let Some(pending) = watches.get(&watch_id) else {
            return Err(format!("no geolocation watch {watch_id} is running"));
        };
        match position {
            Some(position) => pending.watch.update(to_position_data(position)),
            None => pending
                .watch
                .error(servo::GeolocationError::position_unavailable(
                    "The location provider stopped giving positions.",
                )),
        }
        Ok(())
    })
}

/// The numbers the protocol carries, as Servo's own position type.
fn to_position_data(position: crate::protocol::GeoPosition) -> servo::GeolocationPositionData {
    servo::GeolocationPositionData {
        accuracy: position.accuracy,
        latitude: position.latitude,
        longitude: position.longitude,
        altitude: position.altitude,
        altitude_accuracy: position.altitude_accuracy,
        heading: position.heading,
        speed: position.speed,
    }
}

/// Drops every request and watch of a tab that is gone, and returns the ids of
/// the watches it dropped. A dropped request sends Servo's "no response" error,
/// so the page learns a definite answer instead of waiting; a dropped watch
/// simply stops receiving updates.
///
/// Servo 0.8 stops a document's watches when its `Window` is torn down, but a
/// navigation does not reach that path in time (measured in
/// `tests/compat_geolocation.rs`), so the host also drops them when a new load
/// starts. A location subscription must never outlive the document that asked.
fn forget_geolocation_of(tab_id: u64) -> Vec<u64> {
    PENDING_GEO.with(|slot| {
        let mut pending = slot.borrow_mut();
        let gone: Vec<u64> = pending
            .iter()
            .filter(|(_, entry)| entry.tab_id == tab_id)
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            pending.remove(&id);
        }
    });
    GEO_WATCHES.with(|slot| {
        let mut watches = slot.borrow_mut();
        let gone: Vec<u64> = watches
            .iter()
            .filter(|(_, entry)| entry.tab_id == tab_id)
            .map(|(id, _)| *id)
            .collect();
        for id in &gone {
            watches.remove(id);
        }
        gone
    })
}

/// The origin of a page, as the engine parsed it, for a permission record.
fn origin_of(url: &Url) -> String {
    match url.origin() {
        url::Origin::Tuple(..) => url.origin().ascii_serialization(),
        _ => "null".to_string(),
    }
}

/// The origin of the document a webview shows, or `null` when it has none.
fn page_origin(webview: &WebView) -> String {
    webview
        .url()
        .map(|url| origin_of(&url))
        .unwrap_or_else(|| "null".to_string())
}

/// Servo's permission feature, as the name a page uses.
#[allow(unreachable_patterns)]
fn permission_feature_name(feature: servo::PermissionFeature) -> &'static str {
    use servo::PermissionFeature as Feature;
    match feature {
        Feature::Geolocation => "geolocation",
        Feature::Notifications => "notifications",
        Feature::Push => "push",
        Feature::Midi => "midi",
        Feature::Camera => "camera",
        Feature::Microphone => "microphone",
        Feature::Speaker => "speaker",
        Feature::DeviceInfo => "device-info",
        Feature::BackgroundSync => "background-sync",
        Feature::Bluetooth => "bluetooth",
        Feature::PersistentStorage => "persistent-storage",
        Feature::ScreenWakeLock(_) => "screen-wake-lock",
        Feature::Gamepad => "gamepad",
        _ => "unknown",
    }
}

/// Compatibility bridge for YouTube's search page.
///
/// The page builds its result list but never runs its own "show contents"
/// step here, so `ytd-two-column-search-results-renderer` keeps the `hidden`
/// attribute and the list stays invisible. This runs the page's own handler
/// once, only on the search page and only when the list has items. It does not
/// change the DOM itself. See `docs/M2_G4_14_INVESTIGATION.md`.
const SHOW_SEARCH_CONTENTS_SCRIPT: &str = r#"(() => {
  if (location.hostname !== "www.youtube.com" || location.pathname !== "/results") return "no";
  const search = document.querySelector("ytd-search");
  const box = document.querySelector("ytd-two-column-search-results-renderer");
  if (!search || !box) return "no";
  if (box.getAttribute("hidden") === null) return "visible";
  if (box.querySelectorAll("ytd-video-renderer").length === 0) return "empty";
  if (typeof search.onYtShowSearchContentsCommand !== "function") return "no handler";
  search.onYtShowSearchContentsCommand();
  return "shown";
})()"#;

/// Wakes the winit loop when Servo has work.
#[derive(Clone)]
struct Waker(EventLoopProxy<Command>);

impl servo::EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn servo::EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        let _ = self.0.send_event(Command::Wake);
    }
}

/// Bridges Servo's delegate callbacks to the host event loop.
struct PageDelegate {
    tab_id: u64,
    proxy: EventLoopProxy<Command>,
    /// The last media error that was reported, so one broken element does not
    /// fill the log with the same line on every callback.
    last_media_error: Arc<Mutex<Option<String>>>,
    /// The extension files the page of this tab may load.
    assets: Arc<Assets>,
    /// The address rules this page's loads are cancelled against: the
    /// Developer tools Network view and the extension network service.
    blocks: Arc<Mutex<crate::rules::RuleList>>,
    /// G7: the script this tab's served document starts with.
    start_scripts: Arc<Mutex<HashMap<u64, String>>>,
}

/// G8.4: Servo's clipboard hook, on the same object as the page hook.
///
/// Servo sends the read to the embedder and the page's script thread waits, so
/// the request is parked in `PENDING_CLIPBOARD` and the app reads the system
/// clipboard with GTK. This thread never waits for the app.
impl ClipboardDelegate for PageDelegate {
    /// The page wants the clipboard text.
    ///
    /// The request stays here while the app reads the system clipboard with
    /// GTK, so this thread never blocks. Servo's script thread waits for the
    /// answer; that wait belongs to Servo, not to this loop.
    fn get_text(&self, webview: WebView, request: StringRequest) {
        let origin = webview
            .url()
            .map(|url| origin_of(&url))
            .unwrap_or_else(|| "null".to_string());
        let user_paste = PASTE_EXPECTED.with(|slot| slot.borrow_mut().remove(&self.tab_id));
        let request_id = CLIPBOARD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::debug!(
            tab_id = self.tab_id,
            request_id,
            %origin,
            user_paste,
            "clipboard read requested"
        );
        PENDING_CLIPBOARD.with(|slot| {
            slot.borrow_mut().insert(
                request_id,
                PendingClipboard {
                    tab_id: self.tab_id,
                    request,
                },
            );
        });
        self.report(PageEvent::ClipboardRead {
            tab_id: self.tab_id,
            request_id,
            origin,
            user_paste,
        });
    }

    /// G8.4: the page wrote the clipboard (a copy, a cut, `writeText()`).
    fn set_text(&self, _webview: WebView, new_contents: String) {
        self.report(PageEvent::ClipboardWrite {
            tab_id: self.tab_id,
            text: new_contents,
        });
    }

    /// The page cleared the clipboard.
    fn clear(&self, _webview: WebView) {
        self.report(PageEvent::ClipboardClear {
            tab_id: self.tab_id,
        });
    }
}



impl PageDelegate {
    fn report(&self, event: PageEvent) {
        // A full queue means the loop is gone; nothing to do then.
        let _ = self.proxy.send_event(Command::Page(event));
    }

    /// Runs [`SHOW_SEARCH_CONTENTS_SCRIPT`] for 20 s after a page finishes
    /// loading, at most once every two seconds.
    fn maybe_show_search_contents(&self, webview: WebView) {
        use std::sync::atomic::Ordering::Relaxed;
        static LAST_RUN: AtomicU64 = AtomicU64::new(0);
        let now = now_millis();
        if now.saturating_sub(LAST_LOAD.load(Relaxed)) > 20_000 {
            return;
        }
        let last = LAST_RUN.load(Relaxed);
        if now.saturating_sub(last) < 2000
            || LAST_RUN
                .compare_exchange(last, now, Relaxed, Relaxed)
                .is_err()
        {
            return;
        }
        let tab_id = self.tab_id;
        webview.evaluate_javascript(SHOW_SEARCH_CONTENTS_SCRIPT.to_string(), move |result| {
            tracing::debug!(tab_id, ?result, "search contents bridge");
        });
    }

    fn check_media_error(&self, webview: WebView) {
        let tab_id = self.tab_id;
        let last = self.last_media_error.clone();
        webview.evaluate_javascript(MEDIA_ERROR_SCRIPT.to_string(), move |result| {
            let Ok(JSValue::String(answer)) = result else {
                return;
            };
            let Some(message) = media_error_message(&answer) else {
                return;
            };
            let mut last = last.lock().expect("media error slot");
            if last.as_deref() == Some(message.as_str()) {
                return;
            }
            tracing::warn!(tab_id, %message, "playback error");
            *last = Some(message);
        });
    }
}

/// G8.5: Servo's geolocation hook, on the same object as the page hook.
///
/// Servo already obtained the permission before it calls any of these, so the
/// host only parks the request and asks the app. The app owns the system
/// provider (GeoClue) and answers with plain numbers.
impl servo::GeolocationDelegate for PageDelegate {
    fn request_position(&self, webview: WebView, request: servo::PositionRequest) {
        let request_id = GEO_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let high_accuracy = request.options().high_accuracy;
        let origin = page_origin(&webview);
        tracing::info!(
            tab_id = self.tab_id,
            request_id,
            %origin,
            high_accuracy,
            "geolocation request"
        );
        PENDING_GEO.with(|slot| {
            slot.borrow_mut().insert(
                request_id,
                PendingGeoRequest {
                    tab_id: self.tab_id,
                    request,
                },
            );
        });
        self.report(PageEvent::GeolocationRequest {
            tab_id: self.tab_id,
            request_id,
            origin,
            high_accuracy,
        });
    }

    fn start_watch(&self, webview: WebView, watch: servo::PositionWatch) {
        let watch_id = GEO_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let high_accuracy = watch.options().high_accuracy;
        let origin = page_origin(&webview);
        tracing::info!(
            tab_id = self.tab_id,
            watch_id,
            %origin,
            high_accuracy,
            "geolocation watch started"
        );
        GEO_WATCHES.with(|slot| {
            slot.borrow_mut().insert(
                watch_id,
                PendingGeoWatch {
                    tab_id: self.tab_id,
                    watch,
                },
            );
        });
        self.report(PageEvent::GeolocationWatchStart {
            tab_id: self.tab_id,
            watch_id,
            origin,
            high_accuracy,
        });
    }

    fn stop_watch(&self, _webview: WebView, id: &servo::GeolocationWatchId) {
        // Servo's id carries the pipeline and the page's own watch number; the
        // host's id is what the app knows, so find it by the object it belongs
        // to. The watch is dropped here, which ends the subscription.
        let gone = GEO_WATCHES.with(|slot| {
            let mut watches = slot.borrow_mut();
            let found = watches
                .iter()
                .find(|(_, entry)| entry.watch.id() == *id)
                .map(|(id, _)| *id);
            if let Some(watch_id) = found {
                watches.remove(&watch_id);
            }
            found
        });
        if let Some(watch_id) = gone {
            tracing::info!(
                tab_id = self.tab_id,
                watch_id,
                "geolocation watch stopped"
            );
            self.report(PageEvent::GeolocationWatchStop {
                tab_id: self.tab_id,
                watch_id,
            });
        }
    }
}

impl WebViewDelegate for PageDelegate {
    fn notify_new_frame_ready(&self, webview: WebView) {
        self.maybe_show_search_contents(webview);
        self.report(PageEvent::FrameReady { tab_id: self.tab_id });
    }

    // A playing video, a CSS animation or a scrolling marquee needs the host
    // loop to keep running. The default (do nothing) leaves the loop asleep.
    fn notify_animating_changed(&self, _webview: WebView, animating: bool) {
        self.report(PageEvent::Animating {
            tab_id: self.tab_id,
            animating,
        });
    }

    fn notify_url_changed(&self, _webview: WebView, url: Url) {
        // A search on the results page is a history change, not a new load.
        // Restart the bridge window so the next result list is shown too.
        LAST_LOAD.store(now_millis(), std::sync::atomic::Ordering::Relaxed);
        self.report(PageEvent::Url {
            tab_id: self.tab_id,
            url: url.to_string(),
        });
    }

    fn notify_page_title_changed(&self, _webview: WebView, title: Option<String>) {
        self.report(PageEvent::Title {
            tab_id: self.tab_id,
            title,
        });
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        let state = match status {
            LoadStatus::Started => LoadState::Started,
            LoadStatus::HeadParsed => LoadState::HeadParsed,
            LoadStatus::Complete => LoadState::Complete,
            LoadStatus::Stopped => LoadState::Stopped,
        };
        // G8.5: a new document replaces the old one, so the old one's position
        // requests and watches end here. Servo 0.8 does not report that on a
        // navigation, and a watch must never outlive its document.
        if status == LoadStatus::Started {
            for watch_id in forget_geolocation_of(self.tab_id) {
                self.report(PageEvent::GeolocationWatchStop {
                    tab_id: self.tab_id,
                    watch_id,
                });
            }
        }
        self.report(PageEvent::Load {
            tab_id: self.tab_id,
            status: state,
        });
        if status == LoadStatus::Complete {
            LAST_LOAD.store(now_millis(), std::sync::atomic::Ordering::Relaxed);
            self.check_media_error(webview);
        }
    }

    // A media element that fails after the load (a decode error, an unsupported
    // codec) shows up when playback starts, so check again there.
    fn notify_media_session_event(&self, webview: WebView, _event: MediaSessionEvent) {
        self.check_media_error(webview);
    }

    /// G5.3: everything the page writes to its console, and every script error
    /// that no handler caught. Servo reports both here; the app keeps them for
    /// the page tools panel, so a page that fails can say why.
    fn show_console_message(&self, _webview: WebView, level: ConsoleLogLevel, message: String) {
        let level = match level {
            ConsoleLogLevel::Error => "error",
            ConsoleLogLevel::Warn => "warn",
            ConsoleLogLevel::Info => "info",
            ConsoleLogLevel::Debug => "debug",
            ConsoleLogLevel::Trace => "trace",
            ConsoleLogLevel::Dir => "dir",
            ConsoleLogLevel::Table => "table",
            ConsoleLogLevel::Log => "log",
        };
        // One page can log a very long string; the panel keeps it readable.
        let message: String = message.chars().take(4000).collect();
        self.report(PageEvent::Console {
            tab_id: self.tab_id,
            level: level.to_string(),
            message,
        });
    }

    /// G8.3: the page entered or left fullscreen. Servo sets
    /// `document.fullscreenElement` and fires `fullscreenchange` before this,
    /// so the window follows the DOM and never runs ahead of it.
    fn notify_fullscreen_state_changed(&self, _webview: WebView, is_fullscreen: bool) {
        tracing::info!(
            tab_id = self.tab_id,
            is_fullscreen,
            "page fullscreen state changed"
        );
        self.report(PageEvent::Fullscreen {
            tab_id: self.tab_id,
            is_fullscreen,
        });
    }

    /// G8.5: the page showed a notification.
    ///
    /// Servo's `Notification` constructor already checked the permission, so
    /// this only arrives for a page the user allowed. The app shows it on the
    /// desktop with the origin, so the user always knows which site spoke.
    fn show_notification(&self, webview: WebView, notification: servo::Notification) {
        let origin = page_origin(&webview);
        tracing::info!(
            tab_id = self.tab_id,
            %origin,
            chars = notification.title.chars().count() + notification.body.chars().count(),
            "page notification"
        );
        self.report(PageEvent::Notification {
            tab_id: self.tab_id,
            origin,
            title: notification.title,
            body: notification.body,
            tag: notification.tag,
        });
    }

    /// G8.3: page content asks for a permission. The prompt goes to the app and
    /// the request waits here for its answer; nothing is granted silently.
    fn request_permission(&self, webview: WebView, request: servo::PermissionRequest) {
        let origin = webview
            .url()
            .map(|url| origin_of(&url))
            .unwrap_or_else(|| "null".to_string());
        let feature = permission_feature_name(request.feature());
        let request_id = PERMISSION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(tab_id = self.tab_id, request_id, %origin, feature, "permission requested");
        PENDING_PERMISSIONS.with(|slot| {
            slot.borrow_mut().insert(
                request_id,
                PendingPermission {
                    tab_id: self.tab_id,
                    request,
                },
            );
        });
        self.report(PageEvent::Permission {
            tab_id: self.tab_id,
            request_id,
            origin,
            feature: feature.to_string(),
        });
    }

    // G5: navigation is not a channel for the extension bridge. Denying a
    // `foxium-ext://` navigation stopped the page's own script for the rest of
    // the document's life, so a search page stayed white after any extension
    // call. Calls travel as console lines instead (see `extensions/bridge.rs`).
    fn request_navigation(&self, _webview: WebView, request: NavigationRequest) {
        request.allow();
    }

    fn notify_history_changed(&self, _webview: WebView, entries: Vec<Url>, current: usize) {
        self.report(PageEvent::History {
            tab_id: self.tab_id,
            can_go_back: current > 0,
            can_go_forward: current + 1 < entries.len(),
        });
    }

    fn notify_crashed(&self, _webview: WebView, reason: String, _backtrace: Option<String>) {
        self.report(PageEvent::Crashed {
            tab_id: self.tab_id,
            reason,
        });
    }

    /// G5.6: every web load is seen here before the network, so this is where
    /// an extension file is answered and where the Network view gets its rows.
    ///
    /// A load that is not an extension file is left alone: the call returns
    /// and Servo fetches it as usual.
    fn load_web_resource(&self, _webview: WebView, load: WebResourceLoad) {
        let request = load.request();
        let url = request.url.as_str().to_string();
        // A blocked address is cancelled before the network: the page sees a
        // load failure and the Network view says who blocked it. The resource
        // name is Servo's destination in lowercase, the same name the rule list
        // stores (`document`, `script`, `image`, …).
        let kind = format!("{:?}", request.destination).to_ascii_lowercase();
        let blocked = self
            .blocks
            .lock()
            .map(|rules| rules.blocks(&url, &kind))
            .unwrap_or(false);
        // G8 M7: the request report now comes from the observer with Servo's
        // request id, so it uses the same identity as the response.
        if blocked {
            let response = WebResourceResponse::new(request.url.clone().into_url());
            load.intercept(response).cancel();
            return;
        }
        let Some(reply) = self.assets.serve(&url) else {
            return;
        };
        let mut headers = http::HeaderMap::new();
        if let Ok(value) = http::HeaderValue::from_str(reply.mime) {
            headers.insert(http::header::CONTENT_TYPE, value);
        }
        // A private answer must never reach a shared cache.
        headers.insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        // G7.2.2: a page script loads some files with `fetch()`, not a script
        // tag: Ruffle fetches its WebAssembly module this way. That is a
        // cross-origin request to the loopback address, so without this
        // header the response is unreadable and the player never starts.
        headers.insert(
            http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
            http::HeaderValue::from_static("*"),
        );
        let status = http::StatusCode::from_u16(reply.status)
            .unwrap_or(http::StatusCode::NOT_FOUND);
        // G7: a document that the browser serves for an extension gets its API
        // as the first script of the page, so the page's own scripts find
        // `chrome` where Chrome has it.
        let body = if reply.mime.starts_with("text/html") {
            with_start_script(&reply.body, &self.start_scripts, self.tab_id)
        } else {
            reply.body
        };
        let mut response = WebResourceResponse::new(request.url.clone().into_url())
            .headers(headers)
            .status_code(status);
        response = response.status_message(
            if reply.status == 200 { b"OK".to_vec() } else { b"Refused".to_vec() },
        );
        let mut intercepted = load.intercept(response);
        intercepted.send_body_data(body);
        intercepted.finish();
    }
}


/// The HTML of `body` with `script` as its first script, when the tab has one.
///
/// The script goes right after the opening `<head>` tag, so the document keeps
/// its own encoding, its own `<meta charset>` and its own scripts. A document
/// with no `<head>` gets the script after `<html>`, and a fragment with neither
/// gets it in front.
fn with_start_script(body: &[u8], scripts: &Mutex<HashMap<u64, String>>, tab_id: u64) -> Vec<u8> {
    let script = match scripts.lock() {
        Ok(scripts) => match scripts.get(&tab_id) {
            Some(script) => script.clone(),
            None => return body.to_vec(),
        },
        Err(_) => return body.to_vec(),
    };
    let text = String::from_utf8_lossy(body).to_string();
    let lower = text.to_ascii_lowercase();
    let inline = format!(
        "<script data-foxium-start>{}</script>",
        script.replace("</script", "<\\/script")
    );
    let at = opening_tag_end(&lower, "<head")
        .or_else(|| opening_tag_end(&lower, "<html"))
        .unwrap_or(0);
    let mut out = String::with_capacity(text.len() + inline.len());
    out.push_str(&text[..at]);
    out.push_str(&inline);
    out.push_str(&text[at..]);
    out.into_bytes()
}

/// The byte just after the `>` of the first `tag` in `lower`.
fn opening_tag_end(lower: &str, tag: &str) -> Option<usize> {
    let start = lower.find(tag)?;
    let end = lower[start..].find('>')? + start + 1;
    Some(end)
}

/// Reads the first failing media element, so a failed playback names its cause
/// in the host log instead of failing silently. Read only: it changes nothing
/// in the page.
const MEDIA_ERROR_SCRIPT: &str = r#"
(function () {
  var nodes = document.querySelectorAll('video, audio');
  for (var i = 0; i < nodes.length; i++) {
    var error = nodes[i].error;
    if (error) {
      return JSON.stringify({
        code: error.code,
        message: error.message || '',
        src: (nodes[i].currentSrc || nodes[i].src || '').slice(0, 200)
      });
    }
  }
  return '';
})()
"#;

/// Turns the script's answer into one log line, or `None` when no media
/// element failed.
fn media_error_message(answer: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(answer).ok()?;
    let code = value.get("code")?.as_u64()?;
    let reason = match code {
        1 => "aborted",
        2 => "network",
        3 => "decode",
        4 => "not supported",
        _ => "unknown",
    };
    let detail = value
        .get("message")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let src = value.get("src").and_then(|value| value.as_str()).unwrap_or("");
    let mut message = format!("media element failed: {reason} (code {code})");
    if !detail.is_empty() {
        message.push_str(&format!(", {detail}"));
    }
    if !src.is_empty() {
        message.push_str(&format!(", src {src}"));
    }
    Some(message)
}

/// The Servo state of one host process.
/// G8.6: turns one observed response into one `PageEvent`.
///
/// The observer of the network stack runs on a network thread and knows only
/// the webview. The tap holds the webview ⇄ tab table, so a response can only
/// go to the tab that owns the page that asked: an event of a webview no tab
/// owns is dropped, never guessed.
#[derive(Clone)]
pub struct NetworkTap {
    tabs: Arc<Mutex<HashMap<String, u64>>>,
    observation: Option<crate::observe::Observation>,
    tracker: Arc<Mutex<super::network::RequestTracker>>,
}

impl NetworkTap {
    /// Installs the network observer of this process, with `emit` as the way
    /// out. `emit` runs on a network thread and must not block.
    pub fn install<F>(emit: F, blocks: Arc<Mutex<crate::rules::RuleList>>) -> Self
    where
        F: Fn(PageEvent) + Send + Sync + 'static,
    {
        let tabs: Arc<Mutex<HashMap<String, u64>>> = Arc::new(Mutex::new(HashMap::new()));
        let tracker: Arc<Mutex<super::network::RequestTracker>> =
            Arc::new(Mutex::new(super::network::RequestTracker::default()));
        let table = tabs.clone();
        let active = tracker.clone();
        let rules = blocks.clone();
        let consumer: crate::observe::Consumer = Arc::new(move |event| {
            let tab_id = {
                let Ok(tabs) = table.lock() else {
                    return;
                };
                match tabs.get(&event.webview) {
                    Some(tab_id) => *tab_id,
                    None => return,
                }
            };
            let headers = browser_headers(&event.headers);
            let mapped = if event.phase == crate::observe::ObservedPhase::Started {
                let blocked = rules
                    .lock()
                    .map(|rules| rules.blocks(&event.url, &event.destination))
                    .unwrap_or(false);
                active.lock().ok().and_then(|mut tracker| {
                    tracker.started(&event, tab_id, blocked, headers)
                })
            } else {
                active
                    .lock()
                    .ok()
                    .and_then(|mut tracker| tracker.response(&event, tab_id, headers))
            };
            if let Some(mapped) = mapped {
                emit(mapped);
            }
        });
        let observation = crate::observe::Observation::install_with(Some(consumer));
        Self {
            tabs,
            observation,
            tracker,
        }
    }

    /// Says which tab owns a webview. Called when the page is created.
    pub fn register(&self, webview: &str, tab_id: u64) {
        if let Ok(mut tabs) = self.tabs.lock() {
            tabs.insert(webview.to_string(), tab_id);
        }
    }

    /// Drops the webviews and active requests of a closed tab, so no late
    /// response can reach it and the other tabs stay untouched.
    pub fn forget(&self, tab_id: u64) {
        if let Ok(mut tabs) = self.tabs.lock() {
            tabs.retain(|_, owner| *owner != tab_id);
        }
        if let Ok(mut tracker) = self.tracker.lock() {
            tracker.forget_tab(tab_id);
        }
    }

    /// G8 M7: drops the active requests of a tab when a new top-level document
    /// starts, without touching the tab's map or any other tab.
    pub fn forget_requests(&self, tab_id: u64) {
        if let Ok(mut tracker) = self.tracker.lock() {
            tracker.forget_requests(tab_id);
        }
    }

    /// Turns the events on or off with the Network view.
    pub fn set_enabled(&self, on: bool) {
        if let Some(observation) = &self.observation {
            observation.set_enabled(on);
        }
    }
}

/// The response headers the browser keeps for itself.
///
/// A credential never leaves the host: a cookie, an authorization header or an
/// API key is dropped here, before the protocol message exists. The list is
/// bounded again, because a server cannot be trusted to send few headers.
fn browser_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    const MAX: usize = 24;
    const SENSITIVE: [&str; 7] = [
        "cookie",
        "set-cookie",
        "authorization",
        "proxy-authorization",
        "www-authenticate",
        "x-api-key",
        "x-auth-token",
    ];
    headers
        .iter()
        .filter(|(name, _)| !SENSITIVE.contains(&name.to_ascii_lowercase().as_str()))
        .take(MAX)
        .map(|(name, value)| {
            (
                name.chars().take(64).collect(),
                value.chars().take(512).collect(),
            )
        })
        .collect()
}

pub struct Pages {
    servo: Servo,
    context: Rc<WindowRenderingContext>,
    views: HashMap<u64, WebView>,
    active: u64,
    scale: f32,
    size: PhysicalSize<u32>,
    /// The first frame per tab, so `FirstFrame` is sent once per tab.
    painted: Mutex<Vec<u64>>,
    /// The loop proxy, so a script error can be reported from a callback.
    proxy: EventLoopProxy<Command>,
    /// Page zoom per tab (1.0 = 100 %), so a page created later keeps it.
    zoom: HashMap<u64, f32>,
    /// G5.6: the extension files the pages may read, by token.
    assets: Arc<Assets>,
    /// G6/G7.2: the ordered address rules a load is cancelled against.
    blocks: Arc<Mutex<crate::rules::RuleList>>,
    /// G8.6: the response observer and the webview ⇄ tab table.
    tap: NetworkTap,
    /// G7: the script that runs before the scripts of each tab's document.
    start_scripts: Arc<Mutex<HashMap<u64, String>>>,
    /// G8 M11: the isolated worlds of each tab, by name. One name is one
    /// extension, so every content script of an extension shares its world
    /// while no two extensions or the page share one.
    isolated_worlds: IsolatedWorlds,
}

/// G8 M11: numeric world ids for the isolated worlds of the pages. Zero is
/// always the page's own world, so ids start at one.
struct IsolatedWorlds {
    by_key: HashMap<(u64, String), u32>,
    next: u32,
}

impl IsolatedWorlds {
    fn new() -> Self {
        Self {
            by_key: HashMap::new(),
            next: 1,
        }
    }

    fn id_for(&mut self, tab_id: u64, name: &str) -> u32 {
        let key = (tab_id, name.to_string());
        *self.by_key.entry(key).or_insert_with(|| {
            let id = self.next;
            self.next = self.next.wrapping_add(1).max(1);
            id
        })
    }

    fn forget_tab(&mut self, tab_id: u64) {
        self.by_key.retain(|(tab, _), _| *tab != tab_id);
    }
}

impl Pages {
    /// Starts Servo on the host window. No page is created yet.
    pub fn new(
        display: &impl HasDisplayHandle,
        window: &impl HasWindowHandle,
        size: PhysicalSize<u32>,
        scale: f32,
        config_dir: PathBuf,
        proxy: EventLoopProxy<Command>,
    ) -> Result<Self, String> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let context = Rc::new(
            WindowRenderingContext::new(
                display.display_handle().map_err(|error| error.to_string())?,
                window.window_handle().map_err(|error| error.to_string())?,
                size,
            )
            .map_err(|error| format!("rendering context: {error:?}"))?,
        );
        let _ = context.make_current();

        let mut opts = Opts::default();
        opts.config_dir = Some(config_dir);
        // G7.2.1: a page script that an extension injects loads its files from
        // `foxium-extension://`. Servo needs the scheme registered to accept
        // such a load at all (see `crate::assets`), so the asset table goes in
        // before the engine starts.
        let assets = Arc::new(Assets::new());
        // `sandbox` and `multiprocess` keep Servo's defaults (both off). See
        // `docs/M2_G3_RESULTS.md` for what that means for security.
        let servo = ServoBuilder::default()
            .opts(opts)
            .preferences(crate::platform_preferences())
            .protocol_registry(crate::assets::registry(assets.clone()))
            .event_loop_waker(Box::new(Waker(proxy.clone())))
            .build();

        tracing::info!(width = size.width, height = size.height, scale, "servo started");
        let blocks: Arc<Mutex<crate::rules::RuleList>> =
            Arc::new(Mutex::new(crate::rules::RuleList::default()));
        let tap = NetworkTap::install(
            {
                let proxy = proxy.clone();
                move |event| {
                    let _ = proxy.send_event(Command::Page(event));
                }
            },
            blocks.clone(),
        );

        Ok(Self {
            servo,
            context,
            views: HashMap::new(),
            active: 0,
            scale,
            size,
            painted: Mutex::new(Vec::new()),
            proxy: proxy.clone(),
            zoom: HashMap::new(),
            assets,
            blocks,
            start_scripts: Arc::new(Mutex::new(HashMap::new())),
            isolated_worlds: IsolatedWorlds::new(),
            // G8.6: every response the network stack sees goes to the host
            // loop as a `PageEvent`, so the app can show it and a tab gets only
            // its own.
            tap,
        })
    }

    /// Creates a WebView for `tab_id` and shows it if it is the active tab.
    ///
    /// `url` is the first document, so a restored tab loads its page directly
    /// and never races its own initial `about:blank`.
    pub fn create_tab(
        &mut self,
        tab_id: u64,
        url: Option<&str>,
        proxy: EventLoopProxy<Command>,
    ) -> Result<(), String> {
        if self.views.contains_key(&tab_id) {
            return Err(format!("tab {tab_id} already exists"));
        }
        let url = Url::parse(url.unwrap_or(BLANK)).map_err(|error| error.to_string())?;
        let delegate = PageDelegate {
            tab_id,
            proxy,
            last_media_error: Arc::new(Mutex::new(None)),
            assets: self.assets.clone(),
            blocks: self.blocks.clone(),
            start_scripts: self.start_scripts.clone(),
        };
        let delegate = Rc::new(delegate);
        let webview = WebViewBuilder::new(&self.servo, self.context.clone())
            .url(url)
            .hidpi_scale_factor(Scale::new(self.scale))
            .delegate(delegate.clone() as Rc<dyn WebViewDelegate>)
            .clipboard_delegate(delegate.clone() as Rc<dyn ClipboardDelegate>)
            .geolocation_delegate(delegate as Rc<dyn servo::GeolocationDelegate>)
            .build();
        // G8.6: the observer knows a webview, not a tab, so the table says
        // which tab owns this page before its first load can be reported.
        self.tap.register(&webview.id().to_string(), tab_id);
        webview.resize(self.size);
        // A tab that is restored, or a page that is created after its zoom was
        // set, starts at that zoom instead of 100 %.
        webview.set_page_zoom(self.zoom_of(tab_id));
        if self.active == 0 {
            self.active = tab_id;
            webview.show();
            webview.set_focused(true);
        } else {
            webview.hide();
            webview.set_focused(false);
        }
        self.views.insert(tab_id, webview);
        tracing::info!(tab_id, active = self.active, "webview created");
        Ok(())
    }

    /// G5.6: lets the page of `tab_id` read `files` of `directory` under
    /// `token`. The engine answers the URLs itself; no socket is opened.
    pub fn register_assets(
        &mut self,
        tab_id: u64,
        token: &str,
        directory: &str,
        files: &[String],
    ) -> Result<(), String> {
        if !self.views.contains_key(&tab_id) {
            return Err(format!("no page for tab {tab_id}"));
        }
        self.assets.register(tab_id, token, directory, files)
    }

    /// G7: the script that runs before the scripts of the tab's document.
    ///
    /// An empty script removes it. It is put into the document when the engine
    /// serves that document from the asset table, so the API exists before the
    /// document's own scripts, as in Chrome.
    pub fn set_start_script(&mut self, tab_id: u64, script: &str) -> Result<(), String> {
        if !self.views.contains_key(&tab_id) {
            return Err(format!("no page for tab {tab_id}"));
        }
        let mut scripts = self
            .start_scripts
            .lock()
            .map_err(|_| "the start script table is poisoned")?;
        if script.is_empty() {
            scripts.remove(&tab_id);
        } else {
            scripts.insert(tab_id, script.to_string());
        }
        Ok(())
    }

    /// G8 M7: a new top-level document abandons the previous document's
    /// active requests. Late events still carry their own id.
    pub fn forget_network_requests(&mut self, tab_id: u64) {
        self.tap.forget_requests(tab_id);
    }

    /// Turns the report of web requests on or off (G6 Network view).
    pub fn watch_network(&mut self, on: bool) {
        // G8.6: a closed panel costs one atomic load per load, no copy of the
        // response metadata and no message.
        self.tap.set_enabled(on);
    }

    /// Replaces the address rules a load is cancelled against. A line is an
    /// encoded rule (see [`crate::rules`]); a line without one is taken as a
    /// lowercase substring to block, which is the Network view's own form and
    /// keeps that view working unchanged. An empty list blocks nothing.
    pub fn set_blocks(&mut self, patterns: &[String]) -> Result<(), String> {
        let mut blocks = self.blocks.lock().map_err(|_| "the block list is poisoned")?;
        let mut encoded: Vec<String> = patterns
            .iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| !pattern.is_empty())
            .take(512)
            .map(|pattern| {
                if crate::rules::Rule::decode(&pattern).is_some() {
                    pattern
                } else {
                    format!("b\tsub\t{}\t", pattern.to_lowercase())
                }
            })
            .collect();
        encoded.shrink_to_fit();
        *blocks = crate::rules::RuleList::parse(&encoded);
        tracing::debug!(rules = blocks.len(), "address rules replaced");
        Ok(())
    }

    /// G8.3: ends the page's fullscreen state through its own API, so
    /// `fullscreenElement` and `fullscreenchange` stay truthful.
    pub fn exit_fullscreen(&mut self, tab_id: u64) -> Result<(), String> {
        const EXIT: &str =
            "if (document.fullscreenElement) { document.exitFullscreen().catch(function () {}); } \"done\"";
        self.evaluate(tab_id, EXIT, "fullscreen-exit", None)
    }

    /// Drops the WebView of `tab_id`. Servo frees the page with it.
    pub fn close_tab(&mut self, tab_id: u64) -> Result<(), String> {
        self.zoom.remove(&tab_id);
        self.isolated_worlds.forget_tab(tab_id);
        // A closed tab cannot answer a prompt: its waiting pages are denied.
        forget_permissions_of(tab_id);
        forget_clipboard_of(tab_id);
        // G8.5: a closed tab keeps no position request and no watch, so the
        // provider is not polled for a page that no longer exists.
        let _ = forget_geolocation_of(tab_id);
        // A closed tab keeps no extension file: its tokens go with it.
        self.assets.forget_tab(tab_id);
        // G8.6: a response for this tab that arrives later is dropped, not
        // delivered to a page that no longer exists.
        self.tap.forget(tab_id);
        let Some(webview) = self.views.remove(&tab_id) else {
            return Ok(());
        };
        // Stop the tab before it is dropped: no focus, no surface, then the
        // WebView is released. Servo frees the page, its renderer, its script
        // threads and its network work with it (G4.20 measured the host going
        // from 84 to 58 OS threads on a playing video tab). One limit is real
        // and documented: Servo 0.8 keeps the idle GStreamer play loop of a
        // video element alive after its page is gone, so a closed video tab
        // leaves one parked thread and its descriptors. Playback and audio do
        // stop; the pipeline is not torn down (`docs/M2_G4_20_RESULTS.md`).
        webview.set_focused(false);
        webview.hide();
        drop(webview);
        if self.active == tab_id {
            self.active = self.views.keys().copied().min().unwrap_or(0);
            if let Some(next) = self.views.get(&self.active) {
                next.show();
                next.set_focused(true);
            }
        }
        tracing::info!(tab_id, active = self.active, "webview closed");
        Ok(())
    }

    pub fn activate_tab(&mut self, tab_id: u64) -> Result<(), String> {
        if !self.views.contains_key(&tab_id) {
            return Err(format!("no page for tab {tab_id}"));
        }
        for (id, webview) in &self.views {
            if *id == tab_id {
                webview.show();
                webview.set_focused(true);
            } else {
                webview.hide();
                webview.set_focused(false);
            }
        }
        self.active = tab_id;
        self.paint();
        Ok(())
    }

    pub fn active_tab(&self) -> u64 {
        self.active
    }

    /// Sets Servo's page zoom for one tab.
    ///
    /// The zoom is stored even when the tab has no page yet, so a page created
    /// later starts at it. Servo's page zoom changes `devicePixelRatio` and
    /// reflows the page; it is not an image scale.
    pub fn set_zoom(&mut self, tab_id: u64, zoom: f32) -> Result<(), String> {
        let zoom = zoom.clamp(crate::protocol::MIN_ZOOM, crate::protocol::MAX_ZOOM);
        self.zoom.insert(tab_id, zoom);
        if let Some(webview) = self.views.get(&tab_id) {
            webview.set_page_zoom(zoom);
        }
        Ok(())
    }

    fn zoom_of(&self, tab_id: u64) -> f32 {
        self.zoom.get(&tab_id).copied().unwrap_or(1.0)
    }

    /// Foxium: mutes or unmutes the media of one tab. Muting is stored by the
    /// media backend, so a player that the page creates later also starts
    /// muted. The choice reaches the top frame and same-origin child frames.
    pub fn set_muted(&mut self, tab_id: u64, muted: bool) -> Result<(), String> {
        let webview = self
            .views
            .get(&tab_id)
            .ok_or_else(|| format!("no page for tab {tab_id}"))?;
        let payload = serde_json::json!({ "muted": muted }).to_string();
        webview.evaluate_javascript_in_isolated_world(payload, AUDIO_MUTE_WORLD, move |result| {
            if let Err(error) = result {
                tracing::debug!(?error, muted, "audio mute evaluation failed");
            }
        });
        Ok(())
    }

    /// Foxium: mutes or unmutes every media instance of this process. The
    /// backend keeps the state, so media created later starts muted too.
    pub fn set_all_muted(&mut self, muted: bool) -> Result<(), String> {
        #[cfg(feature = "engine-servo")]
        servo_media::ServoMedia::get().mute_all(muted);
        #[cfg(not(feature = "engine-servo"))]
        let _ = muted;
        Ok(())
    }

    /// Foxium: remembers a muted website origin in the shared media backend.
    pub fn set_site_muted(&mut self, site: &str, muted: bool) -> Result<(), String> {
        #[cfg(feature = "engine-servo")]
        servo_media::ServoMedia::get().set_site_muted(site, muted);
        #[cfg(not(feature = "engine-servo"))]
        let _ = (site, muted);
        Ok(())
    }

    /// Runs `script` in the page of `tab_id` (G5 content scripts and bridge
    /// answers). A failure comes back as [`PageEvent::ScriptError`] with `tag`,
    /// so the Extension Manager can name the extension that broke.
    pub fn evaluate(
        &mut self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
    ) -> Result<(), String> {
        let world = match world {
            Some(name) => Some(self.isolated_worlds.id_for(tab_id, name)),
            None => None,
        };
        let webview = self
            .views
            .get(&tab_id)
            .ok_or_else(|| format!("no page for tab {tab_id}"))?;
        let proxy = self.proxy.clone();
        let tag = tag.to_string();
        let done = move |result: Result<JSValue, _>| {
            if let Err(error) = result {
                let _ = proxy.send_event(Command::Page(PageEvent::ScriptError {
                    tab_id,
                    tag,
                    message: format!("{error:?}"),
                }));
            }
        };
        match world {
            Some(world) => {
                webview.evaluate_javascript_in_isolated_world(
                    script.to_string(),
                    world,
                    done,
                );
            }
            None => {
                webview.evaluate_javascript(script.to_string(), done);
            }
        }
        Ok(())
    }

    /// G5.4: reads the page's HTML for the Elements view. A JavaScript value
    /// cannot cross a channel, so the answer comes back as [`PageEvent::Html`].
    pub fn page_html(&mut self, tab_id: u64) -> Result<(), String> {
        let webview = self
            .views
            .get(&tab_id)
            .ok_or_else(|| format!("no page for tab {tab_id}"))?;
        let proxy = self.proxy.clone();
        webview.evaluate_javascript(
            "document.documentElement ? document.documentElement.outerHTML : \"\""
                .to_string(),
            move |result| {
                let html = match result {
                    Ok(JSValue::String(html)) => html,
                    Ok(_) => "the page did not answer with text".to_string(),
                    Err(error) => format!("the page did not answer: {error:?}"),
                };
                let _ = proxy.send_event(Command::Page(PageEvent::Html { tab_id, html }));
            },
        );
        Ok(())
    }

    /// G5.4: runs `script` in the page and reports the text it evaluates to.
    /// The Developer tools use it for the element tree and for one node's
    /// styles; the answer comes back as [`PageEvent::Inspect`].
    pub fn inspect(
        &mut self,
        tab_id: u64,
        script: &str,
        tag: &str,
        world: Option<&str>,
        all_frames: bool,
        frame_ids: &[u64],
    ) -> Result<(), String> {
        let world = world.map(|name| self.isolated_worlds.id_for(tab_id, name));
        let use_frames = world.is_some() || all_frames || !frame_ids.is_empty();
        if use_frames {
            // G8 M13: frame-targeted evaluation. The script thread returns a
            // JSON array with one entry per targeted frame.
            let payload = serde_json::json!({
                "world": world.unwrap_or(0),
                "allFrames": all_frames,
                "frameIds": frame_ids,
                "code": script,
            })
            .to_string();
            let webview = self
                .views
                .get(&tab_id)
                .ok_or_else(|| format!("no page for tab {tab_id}"))?;
            let proxy = self.proxy.clone();
            let tag = tag.to_string();
            webview.evaluate_javascript_in_isolated_world(
                payload,
                0x8000_0000,
                move |result| {
                    let json = match result {
                        Ok(JSValue::String(text)) => text,
                        Ok(_) => "[]".to_string(),
                        Err(error) => {
                            format!("the page did not answer: {error:?}")
                        }
                    };
                    let _ = proxy.send_event(Command::Page(PageEvent::Inspect {
                        tab_id,
                        tag,
                        json,
                    }));
                },
            );
            return Ok(());
        }
        let webview = self
            .views
            .get(&tab_id)
            .ok_or_else(|| format!("no page for tab {tab_id}"))?;
        let proxy = self.proxy.clone();
        let tag = tag.to_string();
        webview.evaluate_javascript(script.to_string(), move |result| {
            let json = match result {
                Ok(JSValue::String(text)) => text,
                Ok(_) => String::new(),
                Err(error) => format!("the page did not answer: {error:?}"),
            };
            let _ = proxy.send_event(Command::Page(PageEvent::Inspect { tab_id, tag, json }));
        });
        Ok(())
    }

    /// Loads `url` in `tab_id`. The protocol already checked the scheme.
    pub fn navigate(&mut self, tab_id: u64, url: &str) -> Result<(), String> {
        let parsed = Url::parse(url).map_err(|error| format!("url: {error}"))?;
        let webview = self
            .views
            .get(&tab_id)
            .ok_or_else(|| format!("no page for tab {tab_id}"))?;
        webview.load(parsed);
        Ok(())
    }

    pub fn action(&mut self, tab_id: u64, action: NavAction) -> Result<(), String> {
        let webview = self
            .views
            .get(&tab_id)
            .ok_or_else(|| format!("no page for tab {tab_id}"))?;
        match action {
            NavAction::Back => {
                if webview.can_go_back() {
                    webview.go_back(1);
                }
            }
            NavAction::Forward => {
                if webview.can_go_forward() {
                    webview.go_forward(1);
                }
            }
            NavAction::Reload => webview.reload(),
        }
        Ok(())
    }

    /// New geometry from the app. Device pixels.
    ///
    /// This only records the new size: the surface, the WebViews and a repaint
    /// are cheap, but a full paint is not, and a resize arrives many times per
    /// second while a window is dragged. Painting happens on the next redraw,
    /// which the caller requests. Painting here as well kept the request open
    /// for a whole frame and made every queued resize older than the frame it
    /// was waiting for.
    pub fn resize(&mut self, size: PhysicalSize<u32>, scale: f32) -> Result<(), String> {
        self.size = size;
        self.scale = scale;
        // Servo must do the resize itself. `WebView::resize` compares the
        // rendering context size with the new size and returns early when they
        // match; it then resizes the context, the framebuffer, every view and
        // the document view, and it repaints. Resizing the shared context here
        // first made that comparison always true, so every resize returned
        // before the page re-laid out: the window grew or shrank while the page
        // kept its first viewport and its old frame (G4.19).
        //
        // The scale goes first, so a scale-only change still reaches Servo when
        // the size did not change and the resize below returns early.
        for webview in self.views.values() {
            webview.set_hidpi_scale_factor(Scale::new(scale));
            webview.resize(size);
        }
        Ok(())
    }

    /// Lets Servo run pending work, then paints if it has a new frame.
    pub fn spin(&mut self) {
        self.servo.spin_event_loop();
    }

    /// Paints the active WebView into the window.
    pub fn paint(&self) {
        if let Some(webview) = self.views.get(&self.active) {
            webview.paint();
        }
        self.context.present();
    }

    /// Sends the page focus state to the active WebView.
    pub fn set_focus(&mut self, tab_id: u64, focused: bool) -> Result<(), String> {
        let webview = self
            .views
            .get(&tab_id)
            .ok_or_else(|| format!("no page for tab {tab_id}"))?;
        webview.set_focused(focused);
        Ok(())
    }

    /// A page is ready for its first honest frame.
    pub fn mark_first_frame(&self, tab_id: u64) -> bool {
        let mut painted = self.painted.lock().expect("painted list");
        if painted.contains(&tab_id) {
            return false;
        }
        painted.push(tab_id);
        true
    }

    /// Forgets the first-frame mark of a tab that was closed.
    pub fn forget_first_frame(&self, tab_id: u64) {
        let mut painted = self.painted.lock().expect("painted list");
        painted.retain(|id| *id != tab_id);
    }

    // ---------------------------------------------------------------- input

    fn active_view(&self) -> Option<&WebView> {
        self.views.get(&self.active)
    }

    pub fn mouse_move(&self, x: f32, y: f32) {
        if let Some(webview) = self.active_view() {
            webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
                DevicePoint::new(x, y).into(),
            )));
        }
    }

    pub fn mouse_button(&self, button: MouseButton, pressed: bool, x: f32, y: f32) {
        if let Some(webview) = self.active_view() {
            let action = if pressed {
                MouseButtonAction::Down
            } else {
                MouseButtonAction::Up
            };
            webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                action,
                button,
                DevicePoint::new(x, y).into(),
            )));
        }
    }

    /// A wheel step. `delta_y` follows winit: positive means the wheel turned
    /// away from the user, so the page scrolls up.
    pub fn wheel(&self, x: f32, y: f32, delta_x: f32, delta_y: f32, lines: bool) {
        if let Some(webview) = self.active_view() {
            let (dx, dy) = if lines {
                (delta_x * 76.0, delta_y * 76.0)
            } else {
                (delta_x, delta_y)
            };
            // A wheel event, not a scroll-to: Servo applies it to the element
            // under the pointer, as a browser does.
            webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                WheelDelta {
                    x: f64::from(dx),
                    y: f64::from(dy),
                    z: 0.0,
                    mode: WheelMode::DeltaPixel,
                },
                DevicePoint::new(x, y).into(),
            )));
        }
    }

    /// One key event from the app. `key` and `code` are DOM names, as the app's
    /// mapping produces them (`M2_INPUT_AND_HOST.md` §1.3).
    pub fn key(
        &self,
        tab_id: u64,
        down: bool,
        key: &str,
        code: &str,
        modifiers: u32,
        repeat: bool,
        text: Option<&str>,
    ) {
        let Some(webview) = self.views.get(&tab_id) else {
            return;
        };
        let state = if down {
            servo::KeyState::Down
        } else {
            servo::KeyState::Up
        };
        // G8.4: Servo turns Ctrl+C, Ctrl+X and Ctrl+V into editing actions
        // itself (`editing_action_from_keyboard_event`), so the key is only
        // forwarded. A paste, however, starts a clipboard read, and the browser
        // must not ask for a permission when the user pressed the key. The mark
        // tells the delegate that the next read of this tab belongs to a paste.
        if down && is_paste_key(key, modifiers) {
            PASTE_EXPECTED.with(|slot| {
                slot.borrow_mut().insert(tab_id);
            });
        }
        let key = dom_key(key, text);
        let code = code.parse::<Code>().unwrap_or(Code::Unidentified);
        let event = KeyboardEvent::new_without_event(
            state,
            key,
            code,
            location(code),
            dom_modifiers(modifiers),
            repeat,
            false,
        );
        webview.notify_input_event(InputEvent::Keyboard(event));
    }
}

/// G8.4: whether a key press starts a paste.
///
/// Servo owns the action itself; the browser only needs to know that the
/// clipboard read it is about to see belongs to the user's own key press, so it
/// is answered without a permission prompt. Ctrl+V and the X11 Shift+Insert are
/// the two ways a user pastes.
fn is_paste_key(key: &str, modifiers: u32) -> bool {
    let shift = modifiers & (1 << 0) != 0;
    let ctrl = modifiers & (1 << 1) != 0;
    let alt = modifiers & (1 << 2) != 0;
    if alt {
        return false;
    }
    match (key, ctrl, shift) {
        ("v" | "V", true, false) | ("Insert", false, true) => true,
        _ => false,
    }
}


/// Maps a DOM key name to the key Servo presses.
///
/// A single character or a `text` value is a character key; the names the app
/// produces (`Enter`, `ArrowLeft`, …) map to `NamedKey`. Anything else keeps its
/// text, so no key is silently dropped.
fn dom_key(name: &str, text: Option<&str>) -> Key {
    // A single character is a character key: `a`, `A`, `!`, and the space key
    // (`" "`). It must never be mistaken for a named key.
    if name.chars().count() == 1 {
        return Key::Character(name.to_string());
    }
    // Everything with a DOM key name is a named key: `Enter`, `Shift`, `F5`,
    // `CapsLock`. The names come from the app's mapping, so a parser is enough
    // and there is no second table to keep in step.
    if let Ok(named) = name.parse::<NamedKey>() {
        return Key::Named(named);
    }
    if let Some(text) = text {
        if !text.is_empty() {
            return Key::Character(text.to_string());
        }
    }
    Key::Character(name.to_string())
}

/// The key's side, from its DOM code.
///
/// The app sends `ShiftLeft` and `ShiftRight` as separate codes, so a page can
/// tell the two Shift keys apart even though both are the key `Shift`.
fn location(code: Code) -> Location {
    match code {
        Code::ShiftLeft | Code::ControlLeft | Code::AltLeft | Code::MetaLeft => Location::Left,
        Code::ShiftRight | Code::ControlRight | Code::AltRight | Code::MetaRight => {
            Location::Right
        }
        Code::Numpad0
        | Code::Numpad1
        | Code::Numpad2
        | Code::Numpad3
        | Code::Numpad4
        | Code::Numpad5
        | Code::Numpad6
        | Code::Numpad7
        | Code::Numpad8
        | Code::Numpad9
        | Code::NumpadAdd
        | Code::NumpadSubtract
        | Code::NumpadMultiply
        | Code::NumpadDivide
        | Code::NumpadDecimal
        | Code::NumpadEnter => Location::Numpad,
        _ => Location::Standard,
    }
}

/// The protocol's modifier bits to Servo's modifiers.
fn dom_modifiers(bits: u32) -> Modifiers {
    let mut modifiers = Modifiers::empty();
    if bits & (1 << 0) != 0 {
        modifiers |= Modifiers::SHIFT;
    }
    if bits & (1 << 1) != 0 {
        modifiers |= Modifiers::CONTROL;
    }
    if bits & (1 << 2) != 0 {
        modifiers |= Modifiers::ALT;
    }
    if bits & (1 << 3) != 0 {
        modifiers |= Modifiers::META;
    }
    if bits & (1 << 4) != 0 {
        modifiers |= Modifiers::CAPS_LOCK;
    }
    if bits & (1 << 5) != 0 {
        modifiers |= Modifiers::NUM_LOCK;
    }
    if bits & (1 << 6) != 0 {
        modifiers |= Modifiers::ALT_GRAPH;
    }
    modifiers
}

/// The mouse button of a winit button index, as Servo names it.
pub fn mouse_button(index: u32) -> MouseButton {
    match index {
        1 => MouseButton::Primary,
        2 => MouseButton::Auxiliary,
        3 => MouseButton::Secondary,
        8 => MouseButton::Back,
        9 => MouseButton::Forward,
        other => MouseButton::Other(other as u16),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIFT: u32 = 1 << 0;
    const CTRL: u32 = 1 << 1;
    const ALT: u32 = 1 << 2;

    #[test]
    fn isolated_world_ids_are_stable_per_tab_and_name_and_go_with_a_closed_tab() {
        let mut worlds = IsolatedWorlds::new();
        let a = worlds.id_for(1, "ext-a");
        assert!(a > 0, "zero is the page world");
        assert_eq!(worlds.id_for(1, "ext-a"), a);
        let b = worlds.id_for(1, "ext-b");
        assert_ne!(a, b);
        let other_tab = worlds.id_for(2, "ext-a");
        assert_ne!(a, other_tab);
        worlds.forget_tab(1);
        assert_ne!(worlds.id_for(1, "ext-a"), a);
        assert_eq!(worlds.id_for(2, "ext-a"), other_tab);
    }

    #[test]
    fn the_paste_keys_are_the_two_the_user_knows() {
        assert!(is_paste_key("v", CTRL));
        assert!(is_paste_key("V", CTRL));
        assert!(is_paste_key("Insert", SHIFT));
    }

    #[test]
    fn no_other_key_starts_a_paste() {
        assert!(!is_paste_key("v", 0));
        assert!(!is_paste_key("v", SHIFT));
        assert!(!is_paste_key("v", CTRL | SHIFT));
        assert!(!is_paste_key("v", CTRL | ALT));
        assert!(!is_paste_key("c", CTRL));
        assert!(!is_paste_key("x", CTRL));
        assert!(!is_paste_key("Insert", CTRL));
        assert!(!is_paste_key("t", CTRL));
        assert!(!is_paste_key("Escape", 0));
    }

    /// G7: the start script is the document's first script, and the document
    /// keeps its own head, charset and scripts.
    #[test]
    fn the_start_script_goes_first_in_the_document() {
        let scripts = Mutex::new(HashMap::from([(4u64, "var api = 1;".to_string())]));
        let html = b"<!DOCTYPE html><html><head><meta charset=utf-8><script src=a.js></script></head><body></body></html>";
        let out = String::from_utf8(with_start_script(html, &scripts, 4)).expect("html");
        let start = out.find("<script data-foxium-start>var api = 1;</script>").expect("the script");
        let own = out.find("<script src=a.js>").expect("the page script");
        assert!(start < own, "the API must come before the page's own script");
        assert!(out.contains("<meta charset=utf-8>"), "the head is kept");
        assert!(start > out.find("<head>").expect("head"), "inside the head");

        // A document with no head: after <html>, so nothing is lost.
        let out = String::from_utf8(with_start_script(b"<html><body>x</body></html>", &scripts, 4))
            .expect("html");
        assert!(out.starts_with("<html><script data-foxium-start>"));

        // A tab with no start script gets the document it asked for.
        let unchanged = with_start_script(html, &scripts, 9);
        assert_eq!(unchanged, html.to_vec());

        // A closing tag in the script cannot end the inline element early.
        let scripts = Mutex::new(HashMap::from([(
            5u64,
            "var s = '</script>';".to_string(),
        )]));
        let out = String::from_utf8(with_start_script(html, &scripts, 5)).expect("html");
        assert!(out.contains("<\\/script>"), "{out}");
    }

    #[test]
    fn a_media_error_is_named_in_one_line() {
        let message = media_error_message(
            r#"{"code":4,"message":"","src":"http://127.0.0.1:1/gone.mp4"}"#,
        )
        .expect("a message");
        assert_eq!(
            message,
            "media element failed: not supported (code 4), src http://127.0.0.1:1/gone.mp4"
        );
        let decode = media_error_message(
            r#"{"code":3,"message":"Your GStreamer installation is missing a plug-in.","src":"a.mp4"}"#,
        )
        .expect("a message");
        assert!(decode.contains("decode (code 3)"));
        assert!(decode.contains("missing a plug-in"));
    }

    #[test]
    fn no_media_error_says_nothing() {
        assert_eq!(media_error_message(""), None);
        assert_eq!(media_error_message("not json"), None);
        assert_eq!(media_error_message(r#"{"message":"no code"}"#), None);
    }

    #[test]
    fn letters_become_character_keys() {
        assert_eq!(dom_key("a", Some("a")), Key::Character("a".into()));
        assert_eq!(dom_key("7", Some("7")), Key::Character("7".into()));
    }

    #[test]
    fn named_keys_map_to_servo() {
        assert_eq!(dom_key("Enter", None), Key::Named(NamedKey::Enter));
        assert_eq!(dom_key("ArrowLeft", None), Key::Named(NamedKey::ArrowLeft));
        assert_eq!(dom_key("Escape", None), Key::Named(NamedKey::Escape));
    }

    #[test]
    fn modifier_and_function_names_are_named_keys() {
        assert_eq!(dom_key("Shift", None), Key::Named(NamedKey::Shift));
        assert_eq!(dom_key("Control", None), Key::Named(NamedKey::Control));
        assert_eq!(dom_key("AltGraph", None), Key::Named(NamedKey::AltGraph));
        assert_eq!(dom_key("CapsLock", None), Key::Named(NamedKey::CapsLock));
        assert_eq!(dom_key("F5", None), Key::Named(NamedKey::F5));
        assert_eq!(dom_key("F12", None), Key::Named(NamedKey::F12));
        // A character never becomes a named key, and the space key stays a
        // character.
        assert_eq!(dom_key("A", Some("A")), Key::Character("A".into()));
        assert_eq!(dom_key(" ", Some(" ")), Key::Character(" ".into()));
    }

    #[test]
    fn the_side_of_a_key_comes_from_its_code() {
        assert_eq!(location(Code::ShiftLeft), Location::Left);
        assert_eq!(location(Code::ShiftRight), Location::Right);
        assert_eq!(location(Code::ControlRight), Location::Right);
        assert_eq!(location(Code::NumpadEnter), Location::Numpad);
        assert_eq!(location(Code::KeyA), Location::Standard);
    }

    #[test]
    fn the_lock_bits_reach_servo() {
        assert_eq!(dom_modifiers(1 << 4), Modifiers::CAPS_LOCK);
        assert_eq!(dom_modifiers(1 << 5), Modifiers::NUM_LOCK);
        assert_eq!(dom_modifiers(1 << 6), Modifiers::ALT_GRAPH);
    }

    #[test]
    fn an_unknown_name_keeps_its_text_and_is_never_dropped() {
        assert_eq!(
            dom_key("Control_L", None),
            Key::Character("Control_L".into())
        );
        assert_eq!(dom_key("x", Some("é")), Key::Character("x".into()));
    }

    #[test]
    fn modifier_bits_follow_the_protocol() {
        assert_eq!(dom_modifiers(0), Modifiers::empty());
        assert_eq!(dom_modifiers(1), Modifiers::SHIFT);
        assert_eq!(dom_modifiers(0b1010), Modifiers::CONTROL | Modifiers::META);
    }

    #[test]
    fn mouse_buttons_follow_the_x11_numbering() {
        assert_eq!(mouse_button(1), MouseButton::Primary);
        assert_eq!(mouse_button(2), MouseButton::Auxiliary);
        assert_eq!(mouse_button(3), MouseButton::Secondary);
        assert_eq!(mouse_button(8), MouseButton::Back);
        assert!(matches!(mouse_button(7), MouseButton::Other(7)));
    }

    #[test]
    fn a_block_pattern_cancels_only_what_it_names() {
        let rules = crate::rules::RuleList::parse(&[
            "b\tsub\t/ads.js\t".to_string(),
            "b\tsub\ttracker.\t".to_string(),
        ]);
        assert!(rules.blocks("http://127.0.0.1:8790/ads.js", "script"));
        assert!(rules.blocks("http://tracker.example/x.gif", "image"));
        assert!(!rules.blocks("http://127.0.0.1:8790/page.html", "document"));
        assert!(!crate::rules::RuleList::parse(&[]).blocks("http://127.0.0.1/ads.js", "script"));
    }

    #[test]
    fn a_closed_tab_forgets_its_webviews() {
        // G8.6: a response that arrives after its tab closed has no tab to go
        // to, so it is dropped instead of being given to another tab.
        let tap = NetworkTap {
            tabs: Default::default(),
            observation: None,
            tracker: Default::default(),
        };
        tap.register("webview-one", 7);
        tap.register("webview-two", 8);
        tap.forget(7);
        let tabs = tap.tabs.lock().expect("the table");
        assert!(!tabs.contains_key("webview-one"), "the closed tab is gone");
        assert_eq!(tabs.get("webview-two"), Some(&8), "the open tab stays");
    }

    #[test]
    fn a_response_never_carries_a_credential() {
        let headers = vec![
            ("Cookie".to_string(), "session=secret".to_string()),
            ("Set-Cookie".to_string(), "session=secret".to_string()),
            ("Authorization".to_string(), "Bearer secret".to_string()),
            ("X-Api-Key".to_string(), "secret".to_string()),
            ("Content-Type".to_string(), "text/html".to_string()),
        ];
        let kept = browser_headers(&headers);
        let names: Vec<&str> = kept.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, vec!["Content-Type"], "only the ordinary header stays");
        assert!(
            kept.iter().all(|(_, value)| !value.contains("secret")),
            "no value of a credential survives: {kept:?}"
        );
    }
}
