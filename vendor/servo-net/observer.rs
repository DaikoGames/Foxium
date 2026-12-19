/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Foxium G8.6: one-way observation of the responses this network stack sees.
//!
//! Servo 0.8 has no embedder callback for a response. It builds the metadata in
//! `devtools.rs` and, when the `devtools` feature is off, throws it away. This
//! module gives the embedder that metadata without touching the request, the
//! response or any decision: the observer takes a copy of the facts, returns
//! nothing, and every function here returns immediately when no observer is
//! installed.
//!
//! Nothing in this module copies a response body.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use net_traits::request::Request;
use net_traits::response::Response;

/// A response header list longer than this is cut. A server that sends 200
/// headers must not be able to grow a message.
const MAX_HEADERS: usize = 32;
/// The longest header name this module keeps, in bytes.
const MAX_NAME: usize = 64;
/// The longest header value this module keeps, in bytes.
const MAX_VALUE: usize = 512;
/// The longest redirect chain this module keeps.
const MAX_URL_LIST: usize = 20;
/// The longest URL this module keeps, in bytes.
const MAX_URL: usize = 2048;
/// The longest network error text this module keeps, in bytes.
const MAX_ERROR: usize = 200;

/// Where in the life of a load this event was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservedPhase {
    /// The request is about to go to the network.
    Started,
    /// A response exists. The second event for one request id is the final
    /// state, after the body and after any abort.
    Response,
}

/// What one load looked like, at one phase.
///
/// Every field is a plain value: no Servo object escapes this struct, and it is
/// `Send`, so a consumer can hand it to another thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedEvent {
    pub phase: ObservedPhase,
    /// The webview that asked, as text. Empty when the request names none.
    pub webview: String,
    /// The pipeline that asked, as text. Informational.
    pub pipeline: String,
    /// The request id Servo gave this load. The correlation key.
    pub request: String,
    /// The URL of the request, or of the response when it has one. For a
    /// started event this is the URL of this hop (`current_url`).
    pub url: String,
    /// The referrer of the request, as text. Empty when it has none.
    pub referrer: String,
    pub method: String,
    /// The fetch destination, lowercase (`document`, `image`, `script`, …).
    pub destination: String,
    pub is_main_frame: bool,
    /// How many redirects this request already followed.
    pub redirects: u32,
    /// The status code of the response. `None` before a response exists.
    pub status: Option<u16>,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    /// The redirect chain, oldest first, ending with the final URL.
    pub url_list: Vec<String>,
    /// G8.7: the validated target of a redirect response that the network
    /// stack is about to follow. `None` when the response is not a redirect
    /// that is followed.
    pub redirect_url: Option<String>,
    pub from_cache: bool,
    pub aborted: bool,
    /// The network error, when the load failed instead of answering.
    pub error: Option<String>,
    /// Milliseconds since the Unix epoch, when this event was taken.
    pub at_ms: u64,
}

impl ObservedEvent {
    /// The event for a request that is about to reach the network.
    pub(crate) fn started(request: &Request) -> Self {
        Self {
            phase: ObservedPhase::Started,
            webview: webview_of(request),
            pipeline: pipeline_of(request),
            request: request.id.0.to_string(),
            url: clamp(request.current_url().as_str(), MAX_URL),
            referrer: referrer_of(request),
            method: request.method.as_str().to_string(),
            destination: format!("{:?}", request.destination).to_ascii_lowercase(),
            is_main_frame: is_main_frame(request),
            redirects: request.redirect_count,
            status: None,
            status_text: String::new(),
            headers: bounded_request_headers(request),
            url_list: Vec::new(),
            redirect_url: None,
            from_cache: false,
            aborted: false,
            error: None,
            at_ms: now_ms(),
        }
    }

    /// The event for a response that exists.
    pub(crate) fn response(request: &Request, response: &Response) -> Self {
        let redirect_url = response
            .actual_response()
            .location_url
            .as_ref()
            .and_then(|target| target.as_ref().ok())
            .map(|url| clamp(url.as_str(), MAX_URL));
        Self {
            phase: ObservedPhase::Response,
            webview: webview_of(request),
            pipeline: pipeline_of(request),
            request: request.id.0.to_string(),
            url: {
                let response_url = response.url().cloned();
                let fallback = request.current_url();
                let url = response_url.as_ref().unwrap_or(&fallback);
                clamp(url.as_str(), MAX_URL)
            },
            referrer: referrer_of(request),
            method: request.method.as_str().to_string(),
            destination: format!("{:?}", request.destination).to_ascii_lowercase(),
            is_main_frame: is_main_frame(request),
            redirects: request.redirect_count,
            status: Some(response.status.raw_code()),
            status_text: String::from_utf8_lossy(response.status.message())
                .chars()
                .take(64)
                .collect(),
            headers: bounded_headers(&response.headers),
            url_list: response
                .url_list
                .iter()
                .take(MAX_URL_LIST)
                .map(|url| clamp(url.as_str(), MAX_URL))
                .collect(),
            redirect_url,
            from_cache: !matches!(response.cache_state, net_traits::response::CacheState::None),
            aborted: response.aborted.load(std::sync::atomic::Ordering::Relaxed),
            error: response
                .get_network_error()
                .map(|error| clamp(&format!("{error:?}"), MAX_ERROR)),
            at_ms: now_ms(),
        }
    }
}

/// The sink the embedder installs. It runs on a network thread, so it must
/// return quickly and must not block.
type Sink = Box<dyn Fn(ObservedEvent) + Send + Sync + 'static>;

static SINK: OnceLock<Sink> = OnceLock::new();
/// Whether the embedder wants events. Installed and enabled are separate, so a
/// closed panel costs one atomic load per load, not a copy of the metadata.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// How many events the call sites produced, for a test to prove the path runs.
static REPORTED: AtomicU64 = AtomicU64::new(0);

/// Installs the observer. Returns `false` when one is already installed: the
/// first install wins and a second never replaces it silently.
pub fn set_observer(sink: Sink) -> bool {
    SINK.set(sink).is_ok()
}

/// Turns the events on or off. An observer that is not enabled receives
/// nothing, and the call sites copy nothing.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// True when an observer is installed and enabled. The call sites check this
/// first, so a browser that does not observe pays one atomic load per load.
#[inline]
pub fn is_observing() -> bool {
    ENABLED.load(Ordering::Relaxed) && SINK.get().is_some()
}

/// How many events have reached this module since the process started.
pub fn reported() -> u64 {
    REPORTED.load(Ordering::Relaxed)
}

pub(crate) fn report(event: ObservedEvent) {
    REPORTED.fetch_add(1, Ordering::Relaxed);
    if let Some(sink) = SINK.get() {
        sink(event);
    }
}

/// G8.7: reports the start of one network hop. Called once per `main_fetch`,
/// so a redirected fetch reports every hop with the same request id.
#[inline]
pub(crate) fn report_started(request: &Request) {
    if is_observing() {
        report(ObservedEvent::started(request));
    }
}

/// G8.7: reports one final response of a hop, or a redirect response the
/// network stack is about to follow. Called from one place per fetch instead
/// of from the three DevTools hooks, so an event is never repeated.
#[inline]
pub(crate) fn report_response(request: &Request, response: &Response) {
    if is_observing() {
        report(ObservedEvent::response(request, response));
    }
}

fn webview_of(request: &Request) -> String {
    request
        .target_webview_id
        .map(|id| id.to_string())
        .unwrap_or_default()
}

fn pipeline_of(request: &Request) -> String {
    request
        .pipeline_id
        .map(|id| format!("{id:?}"))
        .unwrap_or_default()
}

fn is_main_frame(request: &Request) -> bool {
    matches!(
        request.destination,
        content_security_policy::Destination::Document
    )
}

fn referrer_of(request: &Request) -> String {
    request
        .referrer
        .to_url()
        .map(|url| clamp(url.as_str(), MAX_URL))
        .unwrap_or_default()
}

fn bounded_request_headers(request: &Request) -> Vec<(String, String)> {
    bounded_headers(&request.headers)
}

fn bounded_headers(headers: &http::HeaderMap) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = headers
        .iter()
        .take(MAX_HEADERS)
        .map(|(name, value)| {
            (
                clamp(name.as_str(), MAX_NAME),
                clamp(value.to_str().unwrap_or("(not text)"), MAX_VALUE),
            )
        })
        .collect();
    headers.sort();
    headers
}

/// Cuts `text` to `limit` bytes on a character boundary.
fn clamp(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}
