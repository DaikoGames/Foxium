//! G8 M7: the `webRequest` extension event data.
//!
//! One request keeps one `requestId` from Servo through every event of its
//! lifecycle. This module only turns the facts the host sent into the JSON an
//! extension reads; it does not invent an id, a status or a header.
//!
//! Supported events:
//!
//! - `onBeforeRequest`: once per network hop, with the hop URL and the request
//!   headers the host already made credential-free;
//! - `onBeforeRedirect`: once per redirect hop the network stack follows;
//! - `onCompleted`: once for the final response, including an HTTP 404 or 500;
//! - `onErrorOccurred`: once instead of `onCompleted` for a failed, aborted or
//!   blocked request.
//!
//! `onBeforeSendHeaders`, `onSendHeaders`, `onHeadersReceived` and
//! `onResponseStarted` are not exposed; see `docs/G8_M7_NETWORK_LIFECYCLE.md`.

use serde_json::{json, Value};

use crate::extensions::manifest;
use crate::extensions::network::chrome_type;

/// The final outcome of one logical request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A redirect hop that the network stack follows.
    Redirect,
    /// A network error, an abort or a block.
    Error,
    /// A final HTTP response, including 4xx and 5xx.
    Completed,
}

/// Decides which final event a response produces. An error or an abort wins
/// over a redirect; a redirect hop is not a completion.
pub fn outcome(redirect_url: Option<&str>, error: Option<&str>, aborted: bool) -> Outcome {
    if error.is_some() || aborted {
        Outcome::Error
    } else if redirect_url.is_some() {
        Outcome::Redirect
    } else {
        Outcome::Completed
    }
}

/// True when the engine must observe the network: the Network panel is open,
/// or an enabled extension holds `webRequest`. Opening or closing the panel
/// therefore never switches observation off while such an extension exists.
pub fn network_watch_needed(panel_open: bool, web_request_extension: bool) -> bool {
    panel_open || web_request_extension
}

/// True when one extension must hear a `webRequest` event for `url`: it is
/// enabled, it holds `webRequest`, and its host permissions cover the address.
/// The Network panel plays no part in this decision.
pub fn listens(
    enabled: bool,
    permissions: &[String],
    host_permissions: &[String],
    url: &str,
) -> bool {
    enabled
        && permissions.iter().any(|held| held == "webRequest")
        && manifest::matches_any(host_permissions, url)
}

fn header_list(headers: &[(String, String)]) -> Vec<Value> {
    headers
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

/// The details of `webRequest.onBeforeRequest` for one hop.
#[allow(clippy::too_many_arguments)]
pub fn before_request_info(
    request_id: &str,
    tab_id: u64,
    method: &str,
    url: &str,
    destination: &str,
    referrer: &str,
    headers: &[(String, String)],
    time_stamp: u64,
) -> Value {
    json!({
        "requestId": request_id,
        "tabId": tab_id,
        "url": url,
        "method": method,
        "type": chrome_type(destination),
        "frameId": 0,
        "parentFrameId": -1,
        "initiator": referrer,
        "timeStamp": time_stamp,
        "requestHeaders": header_list(headers),
    })
}

/// The details of `webRequest.onCompleted` for a final HTTP response.
#[allow(clippy::too_many_arguments)]
pub fn completed_info(
    request_id: &str,
    tab_id: u64,
    method: &str,
    url: &str,
    destination: &str,
    status: u16,
    headers: &[(String, String)],
    from_cache: bool,
    time_stamp: u64,
) -> Value {
    json!({
        "requestId": request_id,
        "tabId": tab_id,
        "url": url,
        "method": method,
        "type": chrome_type(destination),
        "frameId": 0,
        "statusCode": status,
        "fromCache": from_cache,
        "aborted": false,
        "error": null,
        "timeStamp": time_stamp,
        "responseHeaders": header_list(headers),
    })
}

/// The details of `webRequest.onErrorOccurred` for a failed, aborted or
/// blocked request. There is no status code, because no response arrived.
pub fn error_info(
    request_id: &str,
    tab_id: u64,
    method: &str,
    url: &str,
    destination: &str,
    error: &str,
    time_stamp: u64,
) -> Value {
    json!({
        "requestId": request_id,
        "tabId": tab_id,
        "url": url,
        "method": method,
        "type": chrome_type(destination),
        "frameId": 0,
        "error": error,
        "timeStamp": time_stamp,
    })
}

/// The details of `webRequest.onBeforeRedirect` for one redirect hop.
#[allow(clippy::too_many_arguments)]
pub fn redirect_info(
    request_id: &str,
    tab_id: u64,
    method: &str,
    url: &str,
    destination: &str,
    status: u16,
    headers: &[(String, String)],
    redirect_url: &str,
    time_stamp: u64,
) -> Value {
    json!({
        "requestId": request_id,
        "tabId": tab_id,
        "url": url,
        "method": method,
        "type": chrome_type(destination),
        "frameId": 0,
        "statusCode": status,
        "redirectUrl": redirect_url,
        "timeStamp": time_stamp,
        "responseHeaders": header_list(headers),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers() -> Vec<(String, String)> {
        vec![("accept".into(), "text/html".into())]
    }

    #[test]
    fn every_event_of_one_request_keeps_the_same_id() {
        let id = "5401b539-4964-46fc-80e4-43e87df72aea";
        let before = before_request_info(id, 4, "GET", "http://127.0.0.1/a", "script", "", &headers(), 1);
        let done = completed_info(id, 4, "GET", "http://127.0.0.1/a", "script", 200, &headers(), false, 2);
        let error = error_info(id, 4, "GET", "http://127.0.0.1/a", "script", "Connect", 3);
        let redirect = redirect_info(
            id,
            4,
            "GET",
            "http://127.0.0.1/a",
            "script",
            302,
            &headers(),
            "http://127.0.0.1/b",
            4,
        );
        for value in [&before, &done, &error, &redirect] {
            assert_eq!(value["requestId"], id);
            assert_eq!(value["tabId"], 4);
        }
        assert_eq!(done["statusCode"], 200);
        assert_eq!(redirect["redirectUrl"], "http://127.0.0.1/b");
        assert!(error.get("statusCode").is_none());
    }

    #[test]
    fn the_type_uses_the_chrome_name_of_the_servo_destination() {
        let info = before_request_info("id", 1, "GET", "http://127.0.0.1/", "document", "", &[], 1);
        assert_eq!(info["type"], "main_frame");
        let info = before_request_info("id", 1, "GET", "http://127.0.0.1/a.js", "script", "", &[], 1);
        assert_eq!(info["type"], "script");
        let info = before_request_info("id", 1, "GET", "http://127.0.0.1/api", "none", "", &[], 1);
        assert_eq!(info["type"], "xmlhttprequest");
    }

    #[test]
    fn a_redirect_is_not_a_completion_and_an_error_wins() {
        assert_eq!(outcome(Some("http://127.0.0.1/b"), None, false), Outcome::Redirect);
        assert_eq!(outcome(None, Some("Connect"), false), Outcome::Error);
        assert_eq!(outcome(None, None, true), Outcome::Error);
        assert_eq!(outcome(None, None, false), Outcome::Completed);
        assert_eq!(outcome(Some("http://127.0.0.1/b"), Some("LoadCancelled"), false), Outcome::Error);
        assert_eq!(outcome(Some("http://127.0.0.1/b"), None, true), Outcome::Error);
    }

    #[test]
    fn an_extension_keeps_observation_on_with_the_panel_closed() {
        assert!(network_watch_needed(false, true));
        assert!(network_watch_needed(true, true));
        assert!(network_watch_needed(true, false));
        assert!(!network_watch_needed(false, false));
    }

    #[test]
    fn only_an_enabled_permitted_extension_hears_an_address() {
        let web_request = vec!["webRequest".to_string()];
        let hosts = vec!["http://127.0.0.1/*".to_string()];
        let url = "http://127.0.0.1:8080/a";
        assert!(listens(true, &web_request, &hosts, url));
        assert!(!listens(false, &web_request, &hosts, url));
        assert!(!listens(true, &[], &hosts, url));
        assert!(!listens(true, &web_request, &[], url));
        assert!(!listens(true, &web_request, &hosts, "http://example.org/a"));
        assert!(!listens(
            true,
            &["storage".to_string()],
            &hosts,
            url
        ));
    }

    #[test]
    fn headers_travel_as_name_value_objects() {
        let info = before_request_info("id", 1, "GET", "http://127.0.0.1/", "script", "", &headers(), 1);
        assert_eq!(info["requestHeaders"][0]["name"], "accept");
        assert_eq!(info["requestHeaders"][0]["value"], "text/html");
    }

    #[test]
    fn a_completed_response_keeps_its_status_and_cache_flag() {
        let info = completed_info("id", 2, "GET", "http://127.0.0.1/missing", "script", 404, &[], true, 9);
        assert_eq!(info["statusCode"], 404);
        assert_eq!(info["fromCache"], true);
        assert_eq!(info["timeStamp"], 9);
    }
}
