//! The `chrome.*` / `browser.*` prelude and the URL bridge of a content script.
//!
//! Servo 0.8 has no isolated worlds: `WebView::evaluate_javascript` runs in the
//! page's own JavaScript world. A content script therefore cannot "call into"
//! the browser directly. Foxium gives it a small `chrome` object whose calls
//! travel as one console line:
//!
//! 1. `chrome.tabs.query(...)` stores its resolvers and logs
//!    `__foxium_ext__foxium-ext://api/<id>/<request>?t=<token>&args=<json>`.
//! 2. The host's console callback forwards the line to the app, which strips
//!    [`CONSOLE_PREFIX`] and reads it as a call.
//! 3. The app checks the token, performs the call and evaluates
//!    `window.__foxiumExtRespond(<extension-id>, <token>, <request-id>, true, <json>)`
//!    in the same tab.
//! 4. The pending promise settles and the callback (if any) runs.
//!
//! Each extension has its own channel in the page: its own API object, pending
//! calls, event listeners and message listeners. A second extension's prelude
//! cannot replace the first extension's objects or answer its calls.
//!
//! A navigation was tried first: `location.href` to the `foxium-ext://` URL,
//! denied by the host. It works, but denying the navigation stops the page's
//! own script for the rest of the document's life: DuckDuckGo's search page
//! built nothing and stayed white whenever an extension called an API. A
//! console line is only a string, so the page keeps running.
//!
//! ## What the token buys
//!
//! Every injection gets a fresh 32 hex character *capability token*, minted by
//! the browser process for one extension, one tab and one document. The prelude
//! puts it in every call. The app refuses a call whose token it did not mint for
//! that extension in that tab, and refuses a token that has expired. So a page
//! cannot call *another* extension's APIs, and a page in one tab cannot replay a
//! call it saw in another tab.
//!
//! ## What the token does not buy
//!
//! The page and the content script still share one JavaScript world. Page
//! script can read `chrome`, the token and `__foxiumExtPending`, and can call
//! the APIs the extension was granted on that page. Servo 0.8 offers no way to
//! prevent that. Foxium therefore treats injected script as untrusted-with-
//! grants: every privileged decision is made again in the browser process, with
//! the manifest's permissions, the token's binding and the page URL. See
//! `docs/M2_G5_1_INVESTIGATION.md`.
//!
//! ## The API subset
//!
//! `storage.local`, `storage.sync` (one store), `tabs`, `windows`,
//! `notifications`, `action`, `runtime`, `runtime.onMessage`,
//! `runtime.sendMessage` and `runtime.lastError`. Every function takes a
//! callback in the Chrome style and returns a Promise in the Firefox style;
//! `browser.*` is the Promise-only view of the same functions.
//!
//! G6.4 added messaging: `runtime.sendMessage` reaches the background context
//! of the same extension through the browser process, and `runtime.onMessage`
//! receives the messages the background sends to a page. With no background
//! context there is no receiver, and the call fails with the Chrome error for
//! that case. `contextMenus` still does **not** exist: Foxium has no page
//! context menu, and a function that only pretends to work would be worse than
//! a missing one.

use serde_json::{Value, json};

/// What one extension may ask for in one page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentScriptSpec {
    /// The 32 character extension id (hex for a local install, a-p for a
    /// Chrome Web Store install).
    pub id: String,
    /// The manifest permissions Foxium honours.
    pub permissions: Vec<String>,
    /// The host permissions, kept for the record; content scripts only run on
    /// pages that already matched a content script pattern.
    pub host_permissions: Vec<String>,
    /// The capability token of this injection: 32 hex characters.
    pub token: String,
    /// The language `i18n.getUILanguage` reports: the extension's
    /// `default_locale`, or the desktop's locale when it has none.
    pub locale: String,
    /// The `_locales` messages as JSON text, so `i18n.getMessage` answers
    /// without a round trip and stays synchronous, as in Chrome.
    pub messages_json: String,
    /// Whether the manifest declares `action` or `browser_action`.
    pub has_action: bool,
    /// The manifest as JSON text, for `runtime.getManifest()`.
    pub manifest_json: String,
    /// Where `runtime.getURL` points: the engine's own address for this
    /// extension's files, ending in `/`. Empty in a page with no such grant.
    pub assets: String,
    /// G7.2.1: the package is a Firefox add-on, so its content scripts expect
    /// the Xray view of a Firefox content script, including
    /// `navigator.wrappedJSObject`. See [`FIREFOX_NAVIGATOR`].
    pub firefox_xray: bool,
}

/// The largest message one extension may send or receive, in characters. Chrome
/// has no fixed limit; a limit keeps one script from filling the process.
pub const MAX_MESSAGE_CHARS: usize = 64 * 1024;

/// One API call that arrived through the bridge.
#[derive(Debug, Clone, PartialEq)]
pub struct BridgeCall {
    pub extension_id: String,
    pub request_id: String,
    /// `storage.local.get`, `tabs.query`, `runtime.error`, …
    pub api: String,
    /// The call's arguments; an object without `api`, or its `args` value.
    pub args: Value,
    /// The capability token that came with the call. Empty for `runtime.error`.
    pub token: String,
}

/// The prelude for an extension document. It installs the extension's own
/// `window.chrome` and `window.browser` objects and its private channel.
pub fn prelude(spec: &ContentScriptSpec) -> String {
    render(spec, true, "")
}

/// Builds the shared prelude. An extension document exposes the API object as
/// `window.chrome`; a content script keeps it local, so two extensions in one
/// page never replace each other's objects.
fn render(spec: &ContentScriptSpec, expose_global: bool, inner: &str) -> String {
    let mut script = String::new();
    script.push_str(INSTALL);
    if spec.permissions.iter().any(|permission| permission == "storage") {
        script.push_str(STORAGE);
    }
    if spec.permissions.iter().any(|permission| permission == "tabs") {
        script.push_str(TABS);
    } else if spec
        .permissions
        .iter()
        .any(|permission| permission == "activeTab")
    {
        script.push_str(TABS_CURRENT);
    } else {
        // Chrome exposes `tabs.query` and `tabs.get` without a permission; the
        // address and title of a tab need the permission or its host access.
        // Ruffle's popup looks up the active tab, so this namespace is real.
        script.push_str(TABS_RESTRICTED);
    }
    script.push_str(WINDOWS);
    script.push_str(PERMISSIONS);
    if spec
        .permissions
        .iter()
        .any(|permission| permission == "notifications")
    {
        script.push_str(NOTIFICATIONS);
    }
    if spec.has_action {
        script.push_str(ACTION);
    }
    if spec
        .permissions
        .iter()
        .any(|permission| permission == "scripting")
    {
        script.push_str(SCRIPTING);
    }
    script.push_str(INTEGRATION);
    script.push_str(I18N);
    script.push_str(FACADE);
    if expose_global {
        script.push_str("  window.chrome = chrome;\n  window.browser = browser;\n");
    }
    script.push_str(inner);
    script.push_str("})();\n");

    script
        .replace("__FOXIUM_ID__", &json_string(&spec.id))
        .replace("__FOXIUM_TOKEN__", &json_string(&spec.token))
        .replace("__FOXIUM_ASSETS__", &json_string(&spec.assets))
        .replace("__FOXIUM_MANIFEST__", &json_string(&spec.manifest_json))
        .replace("__FOXIUM_LOCALE__", &json_string(&spec.locale))
        .replace("__FOXIUM_MAX_CALL__", &MAX_CALL_CHARS.to_string())
        .replace("__FOXIUM_MESSAGES__", &json_string(&spec.messages_json))
        .replace("__FOXIUM_PERMISSIONS__", &permission_array(&spec.permissions))
}

/// G8 M13: a MAIN world content script runs as a plain page script. It gets
/// no extension prelude, so page script can see its declarations, and it has
/// no `chrome` or `browser` object.
pub fn main_injection(js: &str) -> String {
    js.to_string()
}

/// The prelude plus the extension's own script, so a throw is reported. The
/// wrapper runs inside the prelude scope and sees only this extension's
/// `chrome` and `browser` view through its local `window`.
pub fn injection(spec: &ContentScriptSpec, js: &str) -> String {
    let wrapper = WRAPPER
        .replace(
            "__FOXIUM_NAVIGATOR__",
            if spec.firefox_xray { FIREFOX_NAVIGATOR } else { "" },
        )
        .replace("__FOXIUM_BODY__", js);
    render(spec, false, &wrapper)
}

/// The language Foxium reports to an extension: `LC_ALL`, `LC_MESSAGES` or
/// `LANG`, reduced to `ll_CC`. Foxium has no language setting of its own, so
/// this is the desktop's language.
pub fn system_locale() -> String {
    for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() && value != "C" && value != "POSIX" {
                let base = value.split('.').next().unwrap_or(value);
                let base = base.split('@').next().unwrap_or(base);
                if !base.is_empty() {
                    return base.replace('-', "_");
                }
            }
        }
    }
    "en_US".into()
}

/// A script that adds or replaces this extension's `<style>` element.
pub fn css_injection(id: &str, css: &str) -> String {
    CSS_TEMPLATE
        .replace("__FOXIUM_STYLE_ID__", &json_string(&format!("foxium-ext-style-{id}")))
        .replace("__FOXIUM_STYLE_CSS__", &json_string(css))
}

/// The prefix of a bridge call in the page console. A console line that starts
/// with it is a `chrome.*` call, never console output for the user.
pub const CONSOLE_PREFIX: &str = "__foxium_ext__";

/// Longest call the console line may carry. The host keeps the first 4000
/// characters of a console message, so a longer call would arrive cut in half.
const MAX_CALL_CHARS: usize = 3500;

/// The bridge URL carried by a console message, or `None` when the line is
/// ordinary console output or names another scheme.
pub fn console_call(message: &str) -> Option<String> {
    let url = message.strip_prefix(CONSOLE_PREFIX)?.trim();
    if url.len() > MAX_CALL_CHARS || !url.starts_with("foxium-ext://") {
        return None;
    }
    Some(url.to_string())
}

/// Parses a bridge URL. `None` for anything that is not a well-formed call.
///
/// Accepted forms:
///
/// - `foxium-ext://api/<id>/<request>?t=<32 hex>&args=<percent-encoded JSON>`,
/// - `foxium-ext://error/<id>?message=<percent-encoded text>`.
///
/// A call without a well-formed `t` is refused: the browser process cannot
/// tell which injection sent it, so it must not act on it.
pub fn parse_bridge_url(url: &str) -> Option<BridgeCall> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "foxium-ext" {
        return None;
    }
    match parsed.host_str()? {
        "api" => {
            let segments: Vec<&str> = parsed.path_segments()?.filter(|part| !part.is_empty()).collect();
            if segments.len() != 2 {
                return None;
            }
            let extension_id = segments[0].to_string();
            if !is_extension_id(&extension_id) {
                return None;
            }
            let request_id = percent_decode(segments[1])?;
            if request_id.is_empty() || request_id.len() > 200 {
                return None;
            }
            let token = parsed
                .query_pairs()
                .find(|(key, _)| key == "t")?
                .1
                .to_string();
            if !is_token(&token) {
                return None;
            }
            let raw = parsed
                .query_pairs()
                .find(|(key, _)| key == "args")
                .map(|(_, value)| value.to_string())?;
            let value: Value = serde_json::from_str(&raw).ok()?;
            let api = value.get("api")?.as_str()?.to_string();
            if api.is_empty() || api.len() > 64 {
                return None;
            }
            let args = match value.get("args") {
                Some(args) => args.clone(),
                None => {
                    let mut rest = value.clone();
                    if let Some(object) = rest.as_object_mut() {
                        object.remove("api");
                    }
                    rest
                }
            };
            Some(BridgeCall {
                extension_id,
                request_id,
                api,
                args,
                token,
            })
        }
        "message" => {
            // The answer of a content-script listener to a message the browser
            // delivered to the page. It carries the token and the id of that
            // delivery, so a page cannot answer a message it never received.
            let segments: Vec<&str> = parsed.path_segments()?.filter(|part| !part.is_empty()).collect();
            if segments.len() != 2 {
                return None;
            }
            let extension_id = segments[0].to_string();
            if !is_extension_id(&extension_id) {
                return None;
            }
            let request_id = percent_decode(segments[1])?;
            if request_id.is_empty() || request_id.len() > 200 {
                return None;
            }
            let token = parsed
                .query_pairs()
                .find(|(key, _)| key == "t")?
                .1
                .to_string();
            if !is_token(&token) {
                return None;
            }
            let raw = parsed
                .query_pairs()
                .find(|(key, _)| key == "args")
                .map(|(_, value)| value.to_string())?;
            let value: Value = serde_json::from_str(&raw).ok()?;
            let response = value.get("response")?.as_str()?.to_string();
            if response.len() > MAX_MESSAGE_CHARS {
                return None;
            }
            Some(BridgeCall {
                extension_id,
                request_id,
                api: "runtime.messageResult".into(),
                args: json!({ "response": response }),
                token,
            })
        }
        "error" => {
            let extension_id = percent_decode(parsed.path().trim_start_matches('/'))?;
            if !is_extension_id(&extension_id) {
                return None;
            }
            let message = parsed
                .query_pairs()
                .find(|(key, _)| key == "message")
                .map(|(_, value)| value.to_string())
                .unwrap_or_default();
            Some(BridgeCall {
                extension_id,
                request_id: String::new(),
                api: "runtime.error".into(),
                args: json!({ "message": message }),
                token: String::new(),
            })
        }
        _ => None,
    }
}

/// The script that settles one pending call in the page. The extension id and
/// the token select the extension's channel; a response cannot settle another
/// extension's request.
pub fn response_script(
    extension_id: &str,
    token: &str,
    request_id: &str,
    ok: bool,
    value: &Value,
) -> String {
    format!(
        "window.__foxiumExtRespond({}, {}, {}, {}, {});",
        json_string(extension_id),
        json_string(token),
        json_string(request_id),
        if ok { "true" } else { "false" },
        json_value(value)
    )
}

/// Whether `api` may run for an extension with `permissions` that declares an
/// action. This is the browser process's own gate: it does not trust the page.
pub fn permitted(api: &str, permissions: &[String], has_action: bool) -> bool {
    let has = |name: &str| permissions.iter().any(|permission| permission == name);
    if api.starts_with("storage.") {
        has("storage")
    } else if api == "tabs.getCurrent" {
        // Chrome answers it for every extension.
        true
    } else if api == "tabs.query" || api == "tabs.get" {
        // Chrome answers these for every extension; the address and title of
        // another tab still need the permission or host access.
        true
    } else if api == "tabs.sendMessage" {
        // Chrome asks for host access, not the `tabs` permission, and Ruffle
        // talks to its content script this way. The browser still refuses a
        // tab with no content script of this extension.
        true
    } else if api.starts_with("tabs.") {
        has("tabs")
    } else if api.starts_with("scripting.") {
        has("scripting")
    } else if api.starts_with("notifications.") {
        has("notifications")
    } else if api.starts_with("action.") {
        has_action
    } else if api.starts_with("history.") {
        has("history")
    } else if api.starts_with("bookmarks.") {
        has("bookmarks")
    } else if api.starts_with("downloads.") {
        has("downloads")
    } else if api.starts_with("permissions.") {
        // Reporting and asking about grants needs no permission in Chrome.
        true
    } else if api.starts_with("windows.") {
        // Reading the window layout needs no permission in Chrome either; the
        // browser process refuses `create`, `update` and `remove`.
        true
    } else {
        api == "runtime.error" || api.starts_with("runtime.")
    }
}

/// [`permitted`] for a caller that does not track `has_action`; kept so the
/// existing call sites keep working. `action.*` is then judged by permission
/// alone, and the browser process still refuses it for a manifest without an
/// action.
pub fn allowed(api: &str, permissions: &[String]) -> bool {
    permitted(api, permissions, true)
}

/// A 32 character extension id: hex for a local install, a-p for a store id.
fn is_extension_id(id: &str) -> bool {
    id.len() == 32
        && id
            .chars()
            .all(|character| character.is_ascii_hexdigit() || ('a'..='p').contains(&character))
}

/// A capability token: 32 lowercase hex characters, as [`crate::extensions::registry::new_id`]
/// mints them. Uppercase is refused so a token has exactly one spelling.
fn is_token(token: &str) -> bool {
    token.len() == 32
        && token
            .chars()
            .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
}

/// JSON for a string, with the line separators escaped as well: they are valid
/// JSON but not valid inside an old JavaScript string literal.
pub fn json_string(text: &str) -> String {
    let encoded = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
    encoded
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn json_value(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "null".to_string())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn permission_array(permissions: &[String]) -> String {
    json_value(&json!(permissions))
}

/// Decodes `%XX` runs. Invalid escapes are refused.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = *bytes.get(index + 1)?;
                let low = *bytes.get(index + 2)?;
                let digit = |byte: u8| -> Option<u8> {
                    match byte {
                        b'0'..=b'9' => Some(byte - b'0'),
                        b'a'..=b'f' => Some(byte - b'a' + 10),
                        b'A'..=b'F' => Some(byte - b'A' + 10),
                        _ => None,
                    }
                };
                out.push(digit(high)? * 16 + digit(low)?);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Everything the prelude always defines: the response function, the pending
/// map, the token, the permission check, the promise transport and `runtime`.
const INSTALL: &str = r#"(function () {
  "use strict";
  var channels = window.__foxiumExtChannels;
  if (!channels || typeof channels !== "object") {
    channels = {};
    window.__foxiumExtChannels = channels;
  }
  var EXT_ID = __FOXIUM_ID__;
  var TOKEN = __FOXIUM_TOKEN__;
  var channel = channels[EXT_ID];
  if (!channel || typeof channel !== "object") {
    channel = {
      extensionId: EXT_ID,
      chrome: {},
      pending: {},
      events: {},
      messages: [],
      changes: [],
      permissionListeners: {},
      tokens: {},
      counter: 0
    };
    channels[EXT_ID] = channel;
  }
  if (!channel.chrome || typeof channel.chrome !== "object") { channel.chrome = {}; }
  if (!channel.pending || typeof channel.pending !== "object") { channel.pending = {}; }
  if (!channel.events || typeof channel.events !== "object") { channel.events = {}; }
  if (!channel.messages || typeof channel.messages.length !== "number") { channel.messages = []; }
  if (!channel.changes || typeof channel.changes.length !== "number") { channel.changes = []; }
  if (!channel.permissionListeners || typeof channel.permissionListeners !== "object") { channel.permissionListeners = {}; }
  if (!channel.tokens || typeof channel.tokens !== "object") { channel.tokens = {}; }
  channel.extensionId = EXT_ID;
  channel.tokens[TOKEN] = true;
  channel.token = TOKEN;
  var pending = channel.pending;
  var GRANTED = __FOXIUM_PERMISSIONS__;
  var MANIFEST = {};
  try {
    MANIFEST = JSON.parse(__FOXIUM_MANIFEST__) || {};
  } catch (ignored) {
    MANIFEST = {};
  }
  // One router for every extension. A response names both the extension and
  // the capability token of the call; a different extension or token cannot
  // settle the pending call.
  window.__foxiumExtRespond = function (extensionId, token, id, ok, value) {
    var target = channels[extensionId];
    if (!target || !target.tokens || !target.tokens[token]) {
      return;
    }
    var entry = target.pending[id];
    if (!entry || entry.token !== token) {
      return;
    }
    delete target.pending[id];
    if (ok) {
      entry.resolve(value);
      return;
    }
    var message = value && value.message ? String(value.message)
      : (value === undefined || value === null ? "Foxium: the call failed" : String(value));
    entry.reject(new Error(message));
  };
  function granted(name) {
    for (var i = 0; i < GRANTED.length; i += 1) {
      if (GRANTED[i] === name) {
        return true;
      }
    }
    return false;
  }
  function hasAny(names) {
    for (var i = 0; i < names.length; i += 1) {
      if (granted(names[i])) {
        return true;
      }
    }
    return false;
  }
  function later(callback, message) {
    if (typeof callback !== "function") {
      return;
    }
    setTimeout(function () {
      var current = chrome;
      if (current && current.runtime) {
        current.runtime.lastError = { message: message };
      }
      try {
        callback(undefined);
      } finally {
        if (current && current.runtime) {
          current.runtime.lastError = null;
        }
      }
    }, 0);
  }
  function refuse(message, callback) {
    if (typeof callback === "function") {
      later(callback, message);
      return undefined;
    }
    return Promise.reject(new Error(message));
  }
  function require(names, callback, api) {
    if (hasAny(names)) {
      return null;
    }
    return refuse("Foxium: the \"" + names[0] + "\" permission is required for " + api, callback);
  }
  function send(api, args) {
    channel.counter = (channel.counter || 0) + 1;
    var requestId = EXT_ID + "-" + channel.counter + "-" + Date.now();
    var promise = new Promise(function (resolve, reject) {
      pending[requestId] = { resolve: resolve, reject: reject, token: TOKEN };
    });
    var url = "foxium-ext://api/" + EXT_ID + "/" + encodeURIComponent(requestId)
      + "?t=" + TOKEN
      + "&args=" + encodeURIComponent(JSON.stringify({ api: api, args: args }));
    if (url.length > __FOXIUM_MAX_CALL__) {
      delete pending[requestId];
      return Promise.reject(new Error("Foxium: the call is too large"));
    }
    try {
      console.log("__foxium_ext__" + url);
    } catch (error) {
      delete pending[requestId];
      return Promise.reject(new Error("Foxium: cannot reach the browser ("
        + String(error && error.message ? error.message : error) + ")"));
    }
    return promise;
  }
  function invoke(api, args, callback) {
    var promise = send(api, args);
    if (typeof callback !== "function") {
      return promise;
    }
    promise.then(function (value) {
      var current = chrome;
      if (current && current.runtime) {
        current.runtime.lastError = null;
      }
      try {
        callback(value);
      } finally {
        if (current && current.runtime) {
          current.runtime.lastError = null;
        }
      }
    }, function (error) {
      var current = chrome;
      if (current && current.runtime) {
        current.runtime.lastError = {
          message: String(error && error.message ? error.message : error)
        };
      }
      try {
        callback(undefined);
      } finally {
        if (current && current.runtime) {
          current.runtime.lastError = null;
        }
      }
    });
    return undefined;
  }
  var chrome = channel.chrome;
  var runtime = chrome.runtime = chrome.runtime || {};
  runtime.id = EXT_ID;
  runtime.lastError = null;
  // The engine answers chrome-extension://, moz-extension:// and
  // foxium-extension:// addresses from the token-scoped asset table (see
  // src/assets.rs) before the network. A script with no grant keeps a scheme
  // with no valid token, which loads nothing.
  var ASSETS = __FOXIUM_ASSETS__;
  runtime.getURL = function (path) {
    var clean = String(path === undefined ? "" : path).replace(/^\/+/, "");
    if (ASSETS) {
      return ASSETS + clean;
    }
    return "foxium-ext://" + EXT_ID + "/" + clean;
  };
  runtime.getManifest = function () {
    return MANIFEST;
  };
  runtime.getPlatformInfo = function (callback) {
    return invoke("runtime.getPlatformInfo", [], callback);
  };
  // G7.2: the events of the browser integration services. Each extension
  // keeps its own listener list in its channel.
  var extEvents = channel.events;
  function __foxiumExtNamedEvent(name) {
    return {
      addListener: function (listener) {
        if (typeof listener !== 'function') { return; }
        if (!extEvents[name]) { extEvents[name] = []; }
        for (var i = 0; i < extEvents[name].length; i += 1) {
          if (extEvents[name][i] === listener) { return; }
        }
        extEvents[name].push(listener);
      },
      removeListener: function (listener) {
        if (!extEvents[name]) { return; }
        for (var i = 0; i < extEvents[name].length; i += 1) {
          if (extEvents[name][i] === listener) { extEvents[name].splice(i, 1); return; }
        }
      },
      hasListener: function (listener) {
        if (!extEvents[name]) { return false; }
        for (var i = 0; i < extEvents[name].length; i += 1) {
          if (extEvents[name][i] === listener) { return true; }
        }
        return false;
      }
    };
  }
  window.__foxiumExtEvent = function (extensionId, name, json) {
    var target = channels[extensionId];
    if (!target || !target.events) { return true; }
    var list = target.events[name];
    if (!list || !list.length) { return true; }
    var payload = {};
    try { payload = JSON.parse(json); } catch (error) { payload = {}; }
    var listeners = list.slice();
    for (var i = 0; i < listeners.length; i += 1) {
      try {
        if (name === 'commands.onCommand') {
          listeners[i](payload.command, payload.tab);
        } else {
          listeners[i](payload);
        }
      } catch (error) {
        // One listener that throws does not stop the others.
      }
    }
    return true;
  };
  // Messages of this extension: the listeners here and, in the browser
  // process, the background context. See docs/G6_4_EXTENSION_RUNTIME.md.
  var messageListeners = channel.messages;
  runtime.sendMessage = function (message, callback) {
    return invoke("runtime.sendMessage", [message], callback);
  };
  runtime.onMessage = {
    addListener: function (listener) {
      if (typeof listener !== "function") {
        return;
      }
      for (var i = 0; i < messageListeners.length; i += 1) {
        if (messageListeners[i] === listener) {
          return;
        }
      }
      messageListeners.push(listener);
    },
    removeListener: function (listener) {
      for (var i = 0; i < messageListeners.length; i += 1) {
        if (messageListeners[i] === listener) {
          messageListeners.splice(i, 1);
          return;
        }
      }
    },
    hasListener: function (listener) {
      for (var i = 0; i < messageListeners.length; i += 1) {
        if (messageListeners[i] === listener) {
          return true;
        }
      }
      return false;
    }
  };
  // One message from the background context. The answer goes back as a bridge
  // line, because a page evaluation has no return value of its own.
  window.__foxiumExtDeliver = function (extensionId, requestId, messageJson, senderJson) {
    var target = channels[extensionId];
    if (!target || !target.messages) { return true; }
    var messageListeners = target.messages;
    var message;
    var sender;
    try {
      message = JSON.parse(messageJson);
    } catch (error) {
      message = undefined;
    }
    try {
      sender = JSON.parse(senderJson);
    } catch (error) {
      sender = {};
    }
    var answered = false;
    var answer;
    var waiting = false;
    function sendResponse(value) {
      if (answered) {
        return;
      }
      answered = true;
      answer = value;
    }
    for (var i = 0; i < messageListeners.length; i += 1) {
      try {
        var result = messageListeners[i](message, sender, sendResponse);
        if (result === true && !answered) {
          // A true return keeps the channel open: the answer comes later
          // through sendResponse, as in Chrome and Firefox.
          waiting = true;
        } else if (result !== undefined && !answered) {
          answered = true;
          answer = result;
        }
      } catch (error) {
        // A listener that throws does not stop the others, as in Chrome.
      }
    }
    function post() {
      var body = "";
      if (answered) {
        try {
          body = JSON.stringify(answer === undefined ? null : answer);
        } catch (error) {
          body = "null";
        }
      }
      var url = "foxium-ext://message/" + extensionId + "/"
        + encodeURIComponent(requestId)
        + "?t=" + (target.token || TOKEN)
        + "&args=" + encodeURIComponent(JSON.stringify({ response: body }));
      try {
        console.log("__foxium_ext__" + url);
      } catch (error) {
        // Without a console there is no way back to the browser.
      }
    }
    if (waiting && !answered) {
      // The answer is awaited, but not forever: a listener that never answers
      // leaves the caller with no receiver, not with a call that hangs.
      var waited = 0;
      (function poll() {
        if (answered || waited >= 2000) {
          answered = true;
          post();
          return;
        }
        waited += 10;
        setTimeout(poll, 10);
      })();
    } else {
      post();
    }
    return true;
  };
  // The changes of the local store of this extension, sent by the browser.
  var changeListeners = channel.changes;
  window.__foxiumExtStorageChanged = function (extensionId, changesJson, area) {
    var target = channels[extensionId];
    if (!target || !target.changes) { return true; }
    var changes;
    try {
      changes = JSON.parse(changesJson);
    } catch (error) {
      changes = {};
    }
    var listeners = target.changes.slice();
    for (var i = 0; i < listeners.length; i += 1) {
      try {
        listeners[i](changes, area || "local");
      } catch (error) {
        // One listener that throws does not stop the others.
      }
    }
    return true;
  };
"#;

/// `storage.local` and `storage.sync`. Foxium has one store, so `sync` answers
/// from the same per-extension file and says so in the manager.
const STORAGE: &str = r#"  var storage = chrome.storage = chrome.storage || {};
  function storageGet(keys, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof keys === "function" ? keys : undefined);
    var denied = require(["storage"], cb, "storage.local.get");
    if (denied !== null) {
      return denied;
    }
    return invoke("storage.local.get", [typeof keys === "function" ? null : keys], cb);
  }
  function storageSet(items, callback) {
    var denied = require(["storage"], callback, "storage.local.set");
    if (denied !== null) {
      return denied;
    }
    return invoke("storage.local.set", [items], callback);
  }
  function storageRemove(keys, callback) {
    var denied = require(["storage"], callback, "storage.local.remove");
    if (denied !== null) {
      return denied;
    }
    return invoke("storage.local.remove", [keys], callback);
  }
  function storageClear(callback) {
    var denied = require(["storage"], callback, "storage.local.clear");
    if (denied !== null) {
      return denied;
    }
    return invoke("storage.local.clear", [], callback);
  }
  storage.local = {
    get: storageGet,
    set: storageSet,
    remove: storageRemove,
    clear: storageClear
  };
  storage.sync = storage.local;
  storage.onChanged = {
    addListener: function (listener) {
      if (typeof listener !== "function") {
        return;
      }
      var list = channel.changes;
      for (var i = 0; i < list.length; i += 1) {
        if (list[i] === listener) {
          return;
        }
      }
      list.push(listener);
    },
    removeListener: function (listener) {
      var list = channel.changes;
      for (var i = 0; i < list.length; i += 1) {
        if (list[i] === listener) {
          list.splice(i, 1);
          return;
        }
      }
    },
    hasListener: function (listener) {
      var list = channel.changes;
      for (var i = 0; i < list.length; i += 1) {
        if (list[i] === listener) {
          return true;
        }
      }
      return false;
    }
  };
  // storage.session keeps the same shape, but the browser process holds its
  // data in memory only: it is gone after a restart, as in Chrome.
  storage.session = {
    get: function (keys, callback) {
      var cb = typeof callback === "function" ? callback
        : (typeof keys === "function" ? keys : undefined);
      var denied = require(["storage"], cb, "storage.session.get");
      if (denied !== null) {
        return denied;
      }
      return invoke("storage.session.get", [typeof keys === "function" ? null : keys], cb);
    },
    set: function (items, callback) {
      var denied = require(["storage"], callback, "storage.session.set");
      if (denied !== null) {
        return denied;
      }
      return invoke("storage.session.set", [items], callback);
    },
    remove: function (keys, callback) {
      var denied = require(["storage"], callback, "storage.session.remove");
      if (denied !== null) {
        return denied;
      }
      return invoke("storage.session.remove", [keys], callback);
    },
    clear: function (callback) {
      var denied = require(["storage"], callback, "storage.session.clear");
      if (denied !== null) {
        return denied;
      }
      return invoke("storage.session.clear", [], callback);
    }
  };
"#;

/// `scripting`, with the `scripting` permission. The browser process does the
/// work in the target tab and checks a host permission for that tab first.
const SCRIPTING: &str = r#"  var scripting = chrome.scripting = chrome.scripting || {};
  scripting.executeScript = function (injection, callback) {
    var denied = require(["scripting"], callback, "scripting.executeScript");
    if (denied !== null) {
      return denied;
    }
    return invoke("scripting.executeScript", [injection], callback);
  };
  scripting.insertCSS = function (injection, callback) {
    var denied = require(["scripting"], callback, "scripting.insertCSS");
    if (denied !== null) {
      return denied;
    }
    return invoke("scripting.insertCSS", [injection], callback);
  };
  scripting.removeCSS = function (injection, callback) {
    var denied = require(["scripting"], callback, "scripting.removeCSS");
    if (denied !== null) {
      return denied;
    }
    return invoke("scripting.removeCSS", [injection], callback);
  };
  // G7.2: a registration is stored by the browser and injected into the same
  // stages a manifest content script uses. It takes effect on the next load of
  // a matching page, or on a document that is still loading at its stage.
  scripting.registerContentScripts = function (scripts, callback) {
    var denied = require(["scripting"], callback, "scripting.registerContentScripts");
    if (denied !== null) {
      return denied;
    }
    return invoke("scripting.registerContentScripts", [scripts || []], callback);
  };
  scripting.getRegisteredContentScripts = function (filter, callback) {
    if (typeof filter === "function") { callback = filter; filter = {}; }
    var denied = require(["scripting"], callback, "scripting.getRegisteredContentScripts");
    if (denied !== null) {
      return denied;
    }
    return invoke("scripting.getRegisteredContentScripts", [filter || {}], callback);
  };
  scripting.unregisterContentScripts = function (filter, callback) {
    if (typeof filter === "function") { callback = filter; filter = {}; }
    var denied = require(["scripting"], callback, "scripting.unregisterContentScripts");
    if (denied !== null) {
      return denied;
    }
    return invoke("scripting.unregisterContentScripts", [filter || {}], callback);
  };
  scripting.updateContentScripts = function (scripts, callback) {
    var denied = require(["scripting"], callback, "scripting.updateContentScripts");
    if (denied !== null) {
      return denied;
    }
    return invoke("scripting.updateContentScripts", [scripts || []], callback);
  };
"#;

/// `i18n`, which needs no permission in Chrome either.
///
/// The messages travel with the prelude, so `getMessage` answers at once with
/// a string, exactly as Chrome and Firefox define it. A key that no locale file
/// defines gives an empty string, also as Chrome does.
const I18N: &str = r#"  var i18n = chrome.i18n = chrome.i18n || {};
  var LOCALE = __FOXIUM_LOCALE__;
  var MESSAGES = {};
  try {
    MESSAGES = JSON.parse(__FOXIUM_MESSAGES__) || {};
  } catch (ignored) {
    MESSAGES = {};
  }
  i18n.getMessage = function (key, substitutions) {
    var name = String(key === undefined ? "" : key).toLowerCase();
    var text = Object.prototype.hasOwnProperty.call(MESSAGES, name)
      ? String(MESSAGES[name]) : "";
    if (!text) {
      return "";
    }
    var list = substitutions === undefined ? []
      : (Object.prototype.toString.call(substitutions) === "[object Array]"
        ? substitutions : [substitutions]);
    return text.replace(/\$(\d)/g, function (whole, digit) {
      var index = parseInt(digit, 10) - 1;
      return index >= 0 && index < list.length ? String(list[index]) : whole;
    });
  };
  i18n.getUILanguage = function () {
    return LOCALE;
  };
  i18n.getAcceptLanguages = function (callback) {
    var value = [LOCALE];
    if (typeof callback === "function") {
      setTimeout(function () {
        callback(value);
      }, 0);
      return undefined;
    }
    return Promise.resolve(value);
  };
"#;

/// `tabs`, with the `tabs` permission.
const TABS: &str = r#"  var tabs = chrome.tabs = chrome.tabs || {};
  tabs.sendMessage = function (tabId, message, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof message === "function" ? message : undefined);
    var denied = require(["tabs"], cb, "tabs.sendMessage");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.sendMessage", [tabId, typeof message === "function" ? undefined : message], cb);
  };
  tabs.query = function (queryInfo, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof queryInfo === "function" ? queryInfo : undefined);
    var denied = require(["tabs"], cb, "tabs.query");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.query", [typeof queryInfo === "function" ? {} : queryInfo], cb);
  };
  tabs.getCurrent = function (callback) {
    var denied = require(["tabs", "activeTab"], callback, "tabs.getCurrent");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.getCurrent", [], callback);
  };
  tabs.get = function (tabId, callback) {
    var denied = require(["tabs"], callback, "tabs.get");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.get", [tabId], callback);
  };
  tabs.create = function (properties, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof properties === "function" ? properties : undefined);
    var denied = require(["tabs"], cb, "tabs.create");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.create", [typeof properties === "function" ? {} : properties], cb);
  };
  tabs.update = function (tabId, properties, callback) {
    var denied = require(["tabs"], callback, "tabs.update");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.update", [tabId, properties], callback);
  };
  tabs.remove = function (tabIds, callback) {
    var denied = require(["tabs"], callback, "tabs.remove");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.remove", [tabIds], callback);
  };
  tabs.onCreated = { addListener: function (l) { __foxiumOn("tabs.onCreated", l); }, removeListener: function (l) { __foxiumOff("tabs.onCreated", l); } };
  tabs.onUpdated = { addListener: function (l) { __foxiumOn("tabs.onUpdated", l); }, removeListener: function (l) { __foxiumOff("tabs.onUpdated", l); } };
  tabs.onRemoved = { addListener: function (l) { __foxiumOn("tabs.onRemoved", l); }, removeListener: function (l) { __foxiumOff("tabs.onRemoved", l); } };
  tabs.onActivated = { addListener: function (l) { __foxiumOn("tabs.onActivated", l); }, removeListener: function (l) { __foxiumOff("tabs.onActivated", l); } };
  tabs.reload = function (tabId, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof tabId === "function" ? tabId : undefined);
    var denied = require(["tabs"], cb, "tabs.reload");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.reload", [typeof tabId === "function" ? null : tabId], cb);
  };
"#;

/// `tabs`, without the permission: the calls Chrome answers for every
/// extension. The browser process still decides what fields it gives back.
const TABS_RESTRICTED: &str = r#"  var tabs = chrome.tabs = chrome.tabs || {};
  tabs.query = function (queryInfo, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof queryInfo === "function" ? queryInfo : undefined);
    return invoke("tabs.query", [typeof queryInfo === "function" ? {} : queryInfo], cb);
  };
  tabs.get = function (tabId, callback) {
    return invoke("tabs.get", [tabId], callback);
  };
  tabs.getCurrent = function (callback) {
    return invoke("tabs.getCurrent", [], callback);
  };
  tabs.sendMessage = function (tabId, message, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof message === "function" ? message : undefined);
    return invoke("tabs.sendMessage", [tabId, typeof message === "function" ? undefined : message], cb);
  };
  tabs.onCreated = { addListener: function (l) { __foxiumOn("tabs.onCreated", l); }, removeListener: function (l) { __foxiumOff("tabs.onCreated", l); } };
  tabs.onUpdated = { addListener: function (l) { __foxiumOn("tabs.onUpdated", l); }, removeListener: function (l) { __foxiumOff("tabs.onUpdated", l); } };
  tabs.onRemoved = { addListener: function (l) { __foxiumOn("tabs.onRemoved", l); }, removeListener: function (l) { __foxiumOff("tabs.onRemoved", l); } };
  tabs.onActivated = { addListener: function (l) { __foxiumOn("tabs.onActivated", l); }, removeListener: function (l) { __foxiumOff("tabs.onActivated", l); } };
"#;

/// `tabs`, with only `activeTab`: the current tab, nothing else.
const TABS_CURRENT: &str = r#"  var tabs = chrome.tabs = chrome.tabs || {};
  tabs.getCurrent = function (callback) {
    var denied = require(["tabs", "activeTab"], callback, "tabs.getCurrent");
    if (denied !== null) {
      return denied;
    }
    return invoke("tabs.getCurrent", [], callback);
  };
"#;

/// `windows`. Reading needs no permission; Foxium has one window, so the
/// browser process answers `getAll`, `getCurrent` and `get`, and refuses the
/// rest with an explicit error.
const WINDOWS: &str = r#"  var windows = chrome.windows = chrome.windows || {};
  windows.getAll = function (queryInfo, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof queryInfo === "function" ? queryInfo : undefined);
    return invoke("windows.getAll", [typeof queryInfo === "function" ? {} : queryInfo], cb);
  };
  windows.getCurrent = function (queryInfo, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof queryInfo === "function" ? queryInfo : undefined);
    return invoke("windows.getCurrent", [typeof queryInfo === "function" ? {} : queryInfo], cb);
  };
  windows.get = function (windowId, callback) {
    return invoke("windows.get", [windowId], callback);
  };
  windows.create = function (properties, callback) {
    var cb = typeof callback === "function" ? callback
      : (typeof properties === "function" ? properties : undefined);
    return invoke("windows.create", [typeof properties === "function" ? {} : properties], cb);
  };
  windows.update = function (windowId, properties, callback) {
    return invoke("windows.update", [windowId, properties], callback);
  };
  windows.remove = function (windowId, callback) {
    return invoke("windows.remove", [windowId], callback);
  };
"#;

/// `permissions`. Chrome needs no permission for it either: it only reports
/// and asks about grants the user can see.
const PERMISSIONS: &str = r#"  var permissions = chrome.permissions = chrome.permissions || {};
  permissions.contains = function (request, callback) {
    return invoke("permissions.contains", [request], callback);
  };
  permissions.getAll = function (callback) {
    return invoke("permissions.getAll", [], callback);
  };
  permissions.request = function (request, callback) {
    return invoke("permissions.request", [request], callback);
  };
  permissions.remove = function (request, callback) {
    return invoke("permissions.remove", [request], callback);
  };
  // G6.5: a grant or a removal that happens while this page lives. The browser
  // sends it with window.__foxiumExtPermissionsChanged.
  function permissionEvent(name) {
    return {
      addListener: function (listener) {
        if (typeof listener !== "function") {
          return;
        }
        var list = channel.permissionListeners;
        if (!list[name]) {
          list[name] = [];
        }
        for (var i = 0; i < list[name].length; i += 1) {
          if (list[name][i] === listener) {
            return;
          }
        }
        list[name].push(listener);
      },
      removeListener: function (listener) {
        var list = channel.permissionListeners;
        if (!list[name]) {
          return;
        }
        for (var i = 0; i < list[name].length; i += 1) {
          if (list[name][i] === listener) {
            list[name].splice(i, 1);
            return;
          }
        }
      },
      hasListener: function (listener) {
        var list = channel.permissionListeners;
        if (!list[name]) {
          return false;
        }
        for (var i = 0; i < list[name].length; i += 1) {
          if (list[name][i] === listener) {
            return true;
          }
        }
        return false;
      }
    };
  }
  permissions.onAdded = permissionEvent("permissions.onAdded");
  permissions.onRemoved = permissionEvent("permissions.onRemoved");
  window.__foxiumExtPermissionsChanged = function (extensionId, name, json) {
    var target = channels[extensionId];
    if (!target || !target.permissionListeners) {
      return true;
    }
    var list = target.permissionListeners;
    if (!list[name]) {
      return true;
    }
    var payload;
    try {
      payload = JSON.parse(json);
    } catch (error) {
      payload = {};
    }
    var listeners = list[name].slice();
    for (var i = 0; i < listeners.length; i += 1) {
      try {
        listeners[i](payload);
      } catch (error) {
        // One listener that throws does not stop the others.
      }
    }
    return true;
  };
"#;

/// `notifications`, with the `notifications` permission.
const NOTIFICATIONS: &str = r#"  var notifications = chrome.notifications = chrome.notifications || {};
  notifications.create = function (idOrOptions, optionsOrCallback, callback) {
    var id = "";
    var options = {};
    var cb = callback;
    if (typeof idOrOptions === "string") {
      id = idOrOptions;
      options = optionsOrCallback;
      if (typeof optionsOrCallback === "function") {
        options = {};
        cb = optionsOrCallback;
      }
    } else {
      options = idOrOptions;
      if (typeof optionsOrCallback === "function") {
        cb = optionsOrCallback;
      }
    }
    var denied = require(["notifications"], cb, "notifications.create");
    if (denied !== null) {
      return denied;
    }
    return invoke("notifications.create", [id, options === undefined ? {} : options], cb);
  };
  notifications.clear = function (id, callback) {
    var denied = require(["notifications"], callback, "notifications.clear");
    if (denied !== null) {
      return denied;
    }
    return invoke("notifications.clear", [id], callback);
  };
"#;

/// `action`, when the manifest declares `action` or `browser_action`.
const ACTION: &str = r#"  var action = chrome.action = chrome.action || {};
  action.setBadgeText = function (details, callback) {
    var denied = require([], callback, "action.setBadgeText");
    if (denied !== null) {
      return denied;
    }
    return invoke("action.setBadgeText", [details], callback);
  };
  action.setTitle = function (details, callback) {
    var denied = require([], callback, "action.setTitle");
    if (denied !== null) {
      return denied;
    }
    return invoke("action.setTitle", [details], callback);
  };
  action.openPopup = function (callback) {
    var denied = require([], callback, "action.openPopup");
    if (denied !== null) {
      return denied;
    }
    return invoke("action.openPopup", [], callback);
  };
  // G7.2: the rest of the action surface. `tabId` is optional, exactly as in
  // Chrome: without it the change is for every tab.
  action.setBadgeBackgroundColor = function (details, callback) {
    return invoke("action.setBadgeBackgroundColor", [details || {}], callback);
  };
  action.setIcon = function (details, callback) {
    return invoke("action.setIcon", [details || {}], callback);
  };
  action.enable = function (tabId, callback) {
    if (typeof tabId === "function") { callback = tabId; tabId = null; }
    return invoke("action.enable", [tabId === undefined ? null : tabId], callback);
  };
  action.disable = function (tabId, callback) {
    if (typeof tabId === "function") { callback = tabId; tabId = null; }
    return invoke("action.disable", [tabId === undefined ? null : tabId], callback);
  };
  action.onClicked = __foxiumExtNamedEvent("action.onClicked");
"#;

/// G7.2: the browser integration namespaces a content script or an extension
/// document may use. Every function is one queued call; the permission gate is
/// in the browser process, never in the page.
const INTEGRATION: &str = r#"  var pageAction = chrome.pageAction = chrome.pageAction || {};
  pageAction.show = function (tabId, callback) {
    return invoke("pageAction.show", [tabId], callback);
  };
  pageAction.hide = function (tabId, callback) {
    return invoke("pageAction.hide", [tabId], callback);
  };
  pageAction.isShown = function (details, callback) {
    if (typeof details === "function") { callback = details; details = {}; }
    return invoke("pageAction.isShown", [(details && details.tabId) || null], callback);
  };
  pageAction.getTitle = function (details, callback) {
    if (typeof details === "function") { callback = details; details = {}; }
    return invoke("pageAction.getTitle", [details || {}], callback);
  };
  pageAction.setTitle = function (details, callback) {
    return invoke("pageAction.setTitle", [details || {}], callback);
  };
  pageAction.setIcon = function (details, callback) {
    return invoke("pageAction.setIcon", [details || {}], callback);
  };
  pageAction.onClicked = __foxiumExtNamedEvent("pageAction.onClicked");

  function integrationAsk(permission, api, args, callback) {
    var names = [permission];
    if (permission === "contextMenus") { names = ["contextMenus", "menus"]; }
    if (permission === "declarativeNetRequest") {
      names = ["declarativeNetRequest", "declarativeNetRequestWithHostAccess",
               "declarativeNetRequestFeedback"];
    }
    var denied = require(names, callback, api);
    if (denied !== null) {
      return denied;
    }
    return invoke(api, args, callback);
  }

  var contextMenus = chrome.contextMenus = chrome.contextMenus || {};
  contextMenus.create = function (properties, callback) {
    return integrationAsk("contextMenus", "contextMenus.create", [properties || {}], callback);
  };
  contextMenus.update = function (id, properties, callback) {
    return integrationAsk("contextMenus", "contextMenus.update", [id, properties || {}], callback);
  };
  contextMenus.remove = function (id, callback) {
    return integrationAsk("contextMenus", "contextMenus.remove", [id], callback);
  };
  contextMenus.removeAll = function (callback) {
    return integrationAsk("contextMenus", "contextMenus.removeAll", [], callback);
  };
  contextMenus.onClicked = __foxiumExtNamedEvent("contextMenus.onClicked");

  var alarms = chrome.alarms = chrome.alarms || {};
  alarms.create = function (name, info, callback) {
    if (typeof info === "function") { callback = info; info = {}; }
    return integrationAsk("alarms", "alarms.create", [String(name), info || {}], callback);
  };
  alarms.get = function (name, callback) {
    return integrationAsk("alarms", "alarms.get", [String(name)], callback);
  };
  alarms.getAll = function (callback) {
    return integrationAsk("alarms", "alarms.getAll", [], callback);
  };
  alarms.clear = function (name, callback) {
    return integrationAsk("alarms", "alarms.clear", [String(name)], callback);
  };
  alarms.clearAll = function (callback) {
    return integrationAsk("alarms", "alarms.clearAll", [], callback);
  };
  alarms.onAlarm = __foxiumExtNamedEvent("alarms.onAlarm");

  var declarativeNetRequest = chrome.declarativeNetRequest = chrome.declarativeNetRequest || {};
  declarativeNetRequest.updateDynamicRules = function (options, callback) {
    return integrationAsk("declarativeNetRequest", "declarativeNetRequest.updateDynamicRules", [options || {}], callback);
  };
  declarativeNetRequest.getDynamicRules = function (callback) {
    return integrationAsk("declarativeNetRequest", "declarativeNetRequest.getDynamicRules", [], callback);
  };
  declarativeNetRequest.updateSessionRules = function (options, callback) {
    return integrationAsk("declarativeNetRequest", "declarativeNetRequest.updateSessionRules", [options || {}], callback);
  };
  declarativeNetRequest.getSessionRules = function (callback) {
    return integrationAsk("declarativeNetRequest", "declarativeNetRequest.getSessionRules", [], callback);
  };
  declarativeNetRequest.getEnabledRulesets = function (callback) {
    return integrationAsk("declarativeNetRequest", "declarativeNetRequest.getEnabledRulesets", [], callback);
  };
  declarativeNetRequest.updateEnabledRulesets = function (options, callback) {
    return integrationAsk("declarativeNetRequest", "declarativeNetRequest.updateEnabledRulesets", [options || {}], callback);
  };
  declarativeNetRequest.isRegexSupported = function (options, callback) {
    return integrationAsk("declarativeNetRequest", "declarativeNetRequest.isRegexSupported", [options || {}], callback);
  };

  var commands = chrome.commands = chrome.commands || {};
  commands.onCommand = __foxiumExtNamedEvent("commands.onCommand");

  // G7.2: observation only. No headers, status or size are invented.
  // G8.6: the response the network stack really saw arrives as onCompleted.
  // G8 M7: every event uses the same requestId; redirects, failures and
  // aborts use the events below.
  var webRequest = chrome.webRequest = chrome.webRequest || {};
  webRequest.onBeforeRequest = __foxiumExtNamedEvent("webRequest.onBeforeRequest");
  webRequest.onBeforeRedirect = __foxiumExtNamedEvent("webRequest.onBeforeRedirect");
  webRequest.onCompleted = __foxiumExtNamedEvent("webRequest.onCompleted");
  webRequest.onErrorOccurred = __foxiumExtNamedEvent("webRequest.onErrorOccurred");
"#;

/// `window.browser`: the same functions, Promise only, as Firefox defines them.
const FACADE: &str = r#"  function wrapNamespace(source) {
    var out = {};
    var key;
    for (key in source) {
      if (!Object.prototype.hasOwnProperty.call(source, key)) {
        continue;
      }
      var value = source[key];
      if (typeof value === "function") {
        out[key] = (function (fn) {
          return function () {
            return fn.apply(null, arguments);
          };
        }(value));
      } else if (value && typeof value === "object" && !Array.isArray(value)) {
        out[key] = wrapNamespace(value);
      } else {
        out[key] = value;
      }
    }
    return out;
  }
  var browser = wrapNamespace(chrome);
"#;

const WRAPPER: &str = r#"(function (__foxiumPageWindow) {
  var window = new Proxy(__foxiumPageWindow, {
    get: function (target, key) {
      if (key === "chrome") { return chrome; }
      if (key === "browser") { return browser; }
      return Reflect.get(target, key, target);
    },
    set: function (target, key, value) {
      if (key === "chrome" || key === "browser") { return false; }
      return Reflect.set(target, key, value, target);
    }
  });
__FOXIUM_NAVIGATOR__
  // G7.3: Servo 0.8's WebAssembly streaming entry points never settle when
  // they get a Response that a script built from a stream. Ruffle wraps its
  // engine download in such a Response for its progress bar and then waits for
  // it forever. This is the same algorithm with the same MIME check, reading
  // the real body with arrayBuffer and compiling/instantiating it. A rejected
  // promise for a wrong MIME type is part of the standard behaviour.
  try {
    var wasmNamespace = window.WebAssembly;
    if (wasmNamespace && typeof wasmNamespace.instantiateStreaming === "function") {
      var streamBytes = function (input) {
        return Promise.resolve(input).then(function (response) {
          var type = response && response.headers && response.headers.get("Content-Type");
          var mime = typeof type === "string" ? type.split(";")[0].trim().toLowerCase() : "";
          if (mime !== "application/wasm" || typeof response.arrayBuffer !== "function") {
            return Promise.reject(new TypeError("WebAssembly streaming compilation failed: the response MIME type is not application/wasm"));
          }
          return response.arrayBuffer();
        });
      };
      wasmNamespace.instantiateStreaming = function (input, imports) {
        return streamBytes(input).then(function (bytes) {
          return wasmNamespace.instantiate(bytes, imports || {});
        });
      };
      wasmNamespace.compileStreaming = function (input) {
        return streamBytes(input).then(function (bytes) {
          return wasmNamespace.compile(bytes);
        });
      };
    }
  } catch (ignored) {
  }
  try {
__FOXIUM_BODY__
  } catch (error) {
    try {
      console.log("__foxium_ext__" + "foxium-ext://error/" + __FOXIUM_ID__
        + "?message=" + encodeURIComponent(String(error && error.message ? error.message : error)));
    } catch (ignored) {
    }
  }
})(window);
"#;

/// G7.2.1: the Firefox view of `navigator` inside a content script.
///
/// A Firefox content script runs in an Xray scope, so `navigator` there has a
/// `wrappedJSObject` that points at the page's own `navigator`. Servo 0.8 has
/// one JavaScript world, so the browser cannot give a real Xray scope. This
/// shim gives the script the same property without touching the page object:
/// `var navigator` shadows the global name inside this one function, and the
/// proxy forwards every other read to the real navigator with the real object
/// as the receiver, so brand checks and getters still work.
///
/// What this is not: an isolation boundary. The script still shares the page's
/// world, and the page can see what the script does. The compatibility layer
/// only supplies the Firefox-specific view that Firefox add-ons such as Ruffle
/// test for before they inject their page script.
const FIREFOX_NAVIGATOR: &str = r#"  var __foxiumNavigator = window.navigator;
  var navigator = __foxiumNavigator;
  try {
    if (__foxiumNavigator && !__foxiumNavigator.wrappedJSObject) {
      navigator = new Proxy(__foxiumNavigator, {
        get: function (target, key) {
          if (key === "wrappedJSObject") {
            return target;
          }
          return Reflect.get(target, key, target);
        }
      });
    }
  } catch (error) {
    navigator = __foxiumNavigator;
  }
"#;

const CSS_TEMPLATE: &str = r#"(function () {
  var styleId = __FOXIUM_STYLE_ID__;
  var style = document.getElementById(styleId);
  if (!style) {
    style = document.createElement("style");
    style.id = styleId;
    (document.head || document.documentElement).appendChild(style);
  }
  style.textContent = __FOXIUM_STYLE_CSS__;
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const TOKEN: &str = "fedcba9876543210fedcba9876543210";
    const MANIFEST: &str = r#"{"manifest_version":3,"name":"Example","version":"1.0.0"}"#;

    fn spec(permissions: &[&str]) -> ContentScriptSpec {
        ContentScriptSpec {
            id: ID.into(),
            permissions: permissions.iter().map(|name| name.to_string()).collect(),
            host_permissions: vec!["http://127.0.0.1:8790/*".into()],
            token: TOKEN.into(),
            locale: "en_US".into(),
            messages_json: r#"{"extname":"Example"}"#.into(),
            has_action: false,
            manifest_json: MANIFEST.into(),
            assets: foxium_engine::assets::base(TOKEN),
            firefox_xray: false,
        }
    }

    #[test]
    fn a_console_call_carries_a_bridge_url() {
        let url = parse_fixture("storage.local.get", json!(["key"]));
        let message = format!("{CONSOLE_PREFIX}{url}");
        assert_eq!(console_call(&message).as_deref(), Some(url.as_str()));
        let carried = console_call(&message).expect("a call");
        assert_eq!(parse_bridge_url(&carried).expect("parses").api, "storage.local.get");
    }

    #[test]
    fn ordinary_console_output_is_not_a_call() {
        assert!(console_call("hello").is_none());
        assert!(console_call(&format!("{CONSOLE_PREFIX}https://example.com/")).is_none());
        assert!(console_call(&format!("{CONSOLE_PREFIX}foxium-ext://api/{ID}/a?t={TOKEN}")).is_some());
    }

    #[test]
    fn geturl_returns_an_address_the_page_can_load() {
        let script = prelude(&spec(&["storage"]));
        // The base is the engine's own address, not the private scheme that
        // Servo cannot load.
        assert!(script.contains(&json_string(&foxium_engine::assets::base(TOKEN))));
        assert!(script.contains("if (ASSETS) {"));
        assert!(script.contains("return ASSETS + clean;"));
    }

    #[test]
    fn a_call_never_navigates_the_page() {
        let script = injection(&spec(&["storage"]), "1;");
        assert!(script.contains("console.log(\"__foxium_ext__\""), "a call goes through the console");
        assert!(
            !script.contains("location.href = \"foxium-ext://"),
            "a call must not move the page"
        );
        assert!(
            !WRAPPER.contains("location.href"),
            "an extension error must not move the page either"
        );
    }

    fn parse_fixture(api: &str, args: serde_json::Value) -> String {
        let payload = json!({ "api": api, "args": args });
        let encoded = serde_json::to_string(&payload).expect("json");
        let encoded: String = encoded
            .chars()
            .map(|character| match character {
                '%' => "%25".to_string(),
                ' ' => "%20".to_string(),
                '#' => "%23".to_string(),
                '&' => "%26".to_string(),
                '+' => "%2B".to_string(),
                '"' => "%22".to_string(),
                other => other.to_string(),
            })
            .collect();
        format!("foxium-ext://api/{ID}/%7Brequest%7D?t={TOKEN}&args={encoded}")
    }

    #[test]
    fn a_bridge_url_with_a_json_array_parses() {
        let url = parse_fixture("tabs.query", json!([{ "active": true }]));
        let call = parse_bridge_url(&url).expect("the URL parses");
        assert_eq!(call.extension_id, ID);
        assert_eq!(call.request_id, "{request}");
        assert_eq!(call.api, "tabs.query");
        assert_eq!(call.args, json!([{ "active": true }]));
        assert_eq!(call.token, TOKEN);
    }

    #[test]
    fn a_flat_payload_keeps_the_rest_of_the_object_as_args() {
        let encoded = "%7B%22api%22%3A%22tabs.remove%22%2C%22tabId%22%3A3%7D";
        let url = format!("foxium-ext://api/{ID}/abc?t={TOKEN}&args={encoded}");
        let call = parse_bridge_url(&url).expect("the URL parses");
        assert_eq!(call.api, "tabs.remove");
        assert_eq!(call.args, json!({ "tabId": 3 }));
    }

    #[test]
    fn the_error_form_parses_as_a_runtime_error() {
        let url = format!("foxium-ext://error/{ID}?message=boom%20%22x%22");
        let call = parse_bridge_url(&url).expect("the URL parses");
        assert_eq!(call.api, "runtime.error");
        assert_eq!(call.args["message"], json!("boom \"x\""));
        assert_eq!(call.extension_id, ID);
        assert!(call.token.is_empty(), "an error report carries no token");
    }

    #[test]
    fn a_malformed_bridge_url_is_refused() {
        let good = parse_fixture("tabs.query", json!([]));
        for url in [
            "https://example.com/".to_string(),
            format!("foxium-ext://api/short/abc?t={TOKEN}&args={}", "%7B%22api%22%3A%22x%22%7D"),
            format!("foxium-ext://api/{ID}/abc"),
            format!("foxium-ext://api/{ID}/abc?args=not-json"),
            format!("foxium-ext://api/{ID}/abc?args=%7B%22no%22%3A1%7D"),
            format!("foxium-ext://wrong/{ID}/abc?t={TOKEN}&args=%7B%22api%22%3A%22x%22%7D"),
            format!("foxium-ext://error/nothex?message=x"),
        ] {
            assert!(parse_bridge_url(&url).is_none(), "{url} must be refused");
        }
        assert!(parse_bridge_url(&good).is_some());
    }

    #[test]
    fn a_call_without_a_token_or_with_a_bad_token_is_refused() {
        let args = "%7B%22api%22%3A%22tabs.query%22%7D";
        for url in [
            format!("foxium-ext://api/{ID}/abc?args={args}"),
            format!("foxium-ext://api/{ID}/abc?t=&args={args}"),
            format!("foxium-ext://api/{ID}/abc?t=abc&args={args}"),
            format!("foxium-ext://api/{ID}/abc?t=zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz&args={args}"),
            format!(
                "foxium-ext://api/{ID}/abc?t={}&args={args}",
                TOKEN.to_uppercase().repeat(1)
            ),
        ] {
            assert!(parse_bridge_url(&url).is_none(), "{url} must be refused");
        }
        assert!(parse_bridge_url(&format!("foxium-ext://api/{ID}/abc?t={TOKEN}&args={args}")).is_some());
    }

    #[test]
    fn a_store_style_extension_id_is_accepted() {
        let store_id = "cjpalhdlnbpafiamejdnhcphjbkeiagm";
        let args = "%7B%22api%22%3A%22runtime.getPlatformInfo%22%7D";
        let url = format!("foxium-ext://api/{store_id}/abc?t={TOKEN}&args={args}");
        let call = parse_bridge_url(&url).expect("a store id parses");
        assert_eq!(call.extension_id, store_id);
    }

    #[test]
    fn the_prelude_names_the_extension_its_grants_and_its_token() {
        let script = prelude(&spec(&["storage"]));
        assert!(script.contains(&format!("\"{ID}\"")), "the id is in the script");
        assert!(script.contains(&format!("\"{TOKEN}\"")), "the token is in the script");
        assert!(script.contains("runtime.id = EXT_ID;"));
        assert!(script.contains("storage.local"));
        assert!(script.contains("runtime.lastError"));
        assert!(script.contains("encodeURIComponent"));
        assert!(script.contains("+ \"?t=\" + TOKEN"), "the token goes into the URL");
    }

    #[test]
    fn a_function_needs_its_permission_to_exist() {
        let empty = prelude(&spec(&[]));
        // Without the permission Chrome still answers `tabs.query` and
        // `tabs.get`; only the writing calls need `tabs`.
        assert!(empty.contains("chrome.tabs"), "restricted tabs exist");
        assert!(!empty.contains("tabs.create"), "no tabs.create without tabs");
        assert!(!empty.contains("tabs.remove"), "no tabs.remove without tabs");
        assert!(!empty.contains("storage.local"), "no storage without storage");
        assert!(!empty.contains("chrome.notifications"), "no notifications");
        assert!(!empty.contains("chrome.action"), "no action without an action entry");
        assert!(empty.contains("chrome.windows"), "windows need no permission");
        assert!(empty.contains("chrome.runtime"), "runtime always exists");

        let tabs = prelude(&spec(&["tabs"]));
        assert!(tabs.contains("chrome.tabs"));
        assert!(!tabs.contains("storage.local"));

        let active = prelude(&spec(&["activeTab"]));
        assert!(active.contains("tabs.getCurrent"));
        assert!(!active.contains("tabs.query"));

        let notifications = prelude(&spec(&["notifications"]));
        assert!(notifications.contains("chrome.notifications"));
        assert!(notifications.contains("notifications.clear"));
    }

    #[test]
    fn storage_sync_is_the_same_store_as_local() {
        let script = prelude(&spec(&["storage"]));
        assert!(script.contains("storage.sync = storage.local;"));
        let refused = prelude(&spec(&[]));
        assert!(!refused.contains("storage.sync"));
    }

    #[test]
    fn an_action_entry_adds_the_action_namespace() {
        let mut with_action = spec(&[]);
        with_action.has_action = true;
        let script = prelude(&with_action);
        assert!(script.contains("chrome.action"));
        assert!(script.contains("action.setBadgeText"));
        assert!(script.contains("action.openPopup"));
    }

    #[test]
    fn the_prelude_offers_both_call_styles() {
        let script = prelude(&spec(&["tabs"]));
        assert!(script.contains("new Promise("), "the promise transport");
        assert!(script.contains("var browser = wrapNamespace(chrome);"));
        assert!(script.contains("window.chrome = chrome;"));
        assert!(script.contains("window.browser = browser;"));
        assert!(script.contains("runtime.getManifest"));
        assert!(script.contains("runtime.getPlatformInfo"));
        // Callback style: the callback is called with the value or undefined,
        // and `lastError` is set for the failure case.
        assert!(script.contains("callback(value)"));
        assert!(script.contains("callback(undefined)"));
        assert!(script.contains("current.runtime.lastError = {"));
    }

    #[test]
    fn two_content_scripts_get_their_own_view_and_pending_state() {
        let mut first = spec(&["storage"]);
        first.id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into();
        first.token = "11111111111111111111111111111111".into();
        let mut second = spec(&["tabs"]);
        second.id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into();
        second.token = "22222222222222222222222222222222".into();
        let a = injection(&first, "window.__a = chrome.runtime.id;");
        let b = injection(&second, "window.__b = chrome.runtime.id;");
        for (script, id) in [(&a, &first.id), (&b, &second.id)] {
            assert!(script.contains(&format!("\"{id}\"")), "the channel is keyed by id");
            assert!(script.contains("channels[EXT_ID]"), "the channel lookup is by extension");
            assert!(script.contains("channel.tokens[TOKEN] = true;"), "the token is registered per extension");
            assert!(script.contains("entry.token !== token"), "responses are token checked");
            assert!(script.contains("var window = new Proxy(__foxiumPageWindow"), "each script has its own window view");
            assert!(!script.contains("window.chrome = chrome;"), "a content script must not replace the page's global chrome");
            assert!(!script.contains("window.__foxiumExtPending"), "no shared pending map");
            assert!(!script.contains("window.__foxiumExtEventListeners"), "no shared event map");
        }
        assert!(a.contains("__a = chrome.runtime.id") && b.contains("__b = chrome.runtime.id"));
    }

    #[test]
    fn a_response_names_the_extension_and_the_token() {
        let script = response_script("ext-a", "token-a", "req-1", true, &json!(null));
        assert!(script.starts_with("window.__foxiumExtRespond(\"ext-a\", \"token-a\", \"req-1\", true, "));
        let mixed = injection(&spec(&["storage"]), "1;");
        assert!(mixed.contains("if (!target || !target.tokens || !target.tokens[token])"));
        assert!(mixed.contains("if (!entry || entry.token !== token)"));
    }

    /// G6.4: messaging exists and it goes to the browser, which refuses it
    /// when the extension has no background context. G7.2 added the context
    /// menu, the alarms and the network namespaces here.
    #[test]
    fn messaging_reaches_the_browser_and_the_integration_apis_exist() {
        let script = prelude(&spec(&["storage", "tabs", "notifications", "activeTab"]));
        assert!(script.contains("runtime.sendMessage"));
        assert!(script.contains("runtime.onMessage"));
        assert!(script.contains("__foxiumExtDeliver"));
        assert!(script.contains("contextMenus.create"));
        assert!(script.contains("alarms.create"));
        assert!(script.contains("declarativeNetRequest.updateDynamicRules"));
        assert!(script.contains("webRequest.onBeforeRequest"));
        assert!(script.contains("webRequest.onBeforeRedirect"));
        assert!(script.contains("webRequest.onCompleted"));
        assert!(script.contains("webRequest.onErrorOccurred"));
        assert!(script.contains("__foxiumExtEvent"));
    }

    #[test]
    fn runtime_get_manifest_receives_the_manifest_json() {
        let script = prelude(&spec(&[]));
        assert!(script.contains("JSON.parse("));
        let quoted = json_string(MANIFEST);
        assert!(script.contains(&quoted), "the manifest text is embedded as a JSON string");
    }

    #[test]
    fn a_hostile_manifest_cannot_break_out_of_the_prelude() {
        let hostile = "{\"name\":\"x\\\");location.href='https://example.com';//\",\n\"version\":\"1\"}";
        let mut with_manifest = spec(&[]);
        with_manifest.manifest_json = hostile.to_string();
        let script = prelude(&with_manifest);
        assert!(script.contains("JSON.parse("));
        // The text only appears inside a serialised JavaScript string: quotes
        // and newlines are escaped, so the call around it stays intact.
        assert!(!script.contains("');location.href='https://example.com';//"));
        assert!(
            script.contains("location.href='https://example.com'"),
            "the text is still present, but escaped inside the string"
        );
        let quoted = json_string(hostile);
        assert!(script.contains(&quoted));
    }

    #[test]
    fn the_prelude_is_plain_es5() {
        for permissions in [vec![], vec!["storage", "tabs"], vec!["activeTab"]] {
            let script = prelude(&spec(&permissions));
            assert!(!script.contains("=>"), "no arrow functions");
            assert!(!script.contains('`'), "no template literals");
            assert!(!script.contains(" const "), "no const");
            assert!(!script.contains(" let "), "no let");
        }
    }

    #[test]
    fn only_a_firefox_script_gets_the_xray_navigator() {
        let chrome = injection(&spec(&[]), "var answer = 1;");
        assert!(!chrome.contains("wrappedJSObject"), "no Firefox view");
        let mut firefox = spec(&[]);
        firefox.firefox_xray = true;
        let script = injection(&firefox, "var answer = 1;");
        assert!(script.contains("wrappedJSObject"), "the property exists");
        assert!(script.contains("var navigator ="), "the global name is local");
        assert!(script.contains("new Proxy(__foxiumNavigator"), "reads go to the real object");
        // The shim is inside the function, so it cannot replace the page's own
        // navigator object.
        assert!(!script.contains("Object.defineProperty(window, \"navigator\""));
        assert!(script.contains("var answer = 1;"));
    }

    #[test]
    fn the_injection_keeps_the_script_and_reports_a_throw() {
        let script = injection(&spec(&["tabs"]), "var answer = 42;");
        assert!(script.contains("var answer = 42;"));
        assert!(script.contains("catch (error)"));
        assert!(script.contains("foxium-ext://error/"));
    }

    #[test]
    fn the_css_injection_escapes_quotes_and_a_closing_tag() {
        let css = "body { content: \"a\" } </style>";
        let script = css_injection(ID, css);
        // The whole stylesheet is one JSON string literal, so a quote or a
        // closing tag in it cannot end the script element or the string.
        assert!(script.contains(&json_string(css)), "the CSS is quoted: {script}");
        assert!(!script.contains("innerHTML"), "the CSS is text, not markup");
        assert!(script.contains("foxium-ext-style-"));
        assert!(script.contains("textContent"));
    }

    #[test]
    fn a_response_script_escapes_its_values() {
        let script = response_script(
            "ext-1",
            "token-1",
            "id-1",
            true,
            &json!({ "message": "a \"quoted\"\nline" }),
        );
        assert!(script.starts_with("window.__foxiumExtRespond(\"ext-1\", \"token-1\", \"id-1\", true, "));
        assert!(script.contains("\\\"quoted\\\""));
        assert!(!script.contains('\n'), "the value has no raw newline");
        let failure = response_script("ext-2", "token-2", "id-2", false, &json!({ "message": "no" }));
        assert!(failure.contains(", false, "));
    }

    #[test]
    fn permissions_follow_the_manifest() {
        let none: Vec<String> = vec![];
        let storage = vec!["storage".to_string()];
        let tabs = vec!["tabs".to_string()];
        let active = vec!["activeTab".to_string()];
        let notifications = vec!["notifications".to_string()];

        assert!(allowed("runtime.error", &none));
        assert!(allowed("runtime.id", &none));
        assert!(!allowed("storage.local.get", &none));
        assert!(allowed("storage.local.get", &storage));
        assert!(allowed("storage.sync.set", &storage));
        assert!(!allowed("storage.local.get", &tabs));
        assert!(allowed("tabs.query", &none), "query needs no permission");
        assert!(allowed("tabs.query", &tabs));
        assert!(!allowed("tabs.create", &none), "writing needs it");
        assert!(allowed("tabs.create", &tabs));
        // G7.2: getCurrent, like query, is open to every extension.
        assert!(allowed("tabs.getCurrent", &storage));
        assert!(allowed("tabs.getCurrent", &tabs));
        assert!(allowed("tabs.getCurrent", &active));
        assert!(!allowed("tabs.create", &active));
        assert!(!allowed("notifications.create", &none));
        assert!(allowed("notifications.create", &notifications));
        assert!(!allowed("bookmarks.get", &tabs));
    }

    #[test]
    fn window_calls_need_no_permission_but_action_calls_need_an_action() {
        let none: Vec<String> = vec![];
        for api in [
            "windows.getAll",
            "windows.getCurrent",
            "windows.get",
            "windows.create",
            "windows.remove",
        ] {
            assert!(permitted(api, &none, false), "{api} needs no permission");
        }
        assert!(!permitted("action.setBadgeText", &none, false));
        assert!(permitted("action.setBadgeText", &none, true));
        assert!(permitted("action.openPopup", &none, true));
        // `allowed` keeps the old signature and does not look at the action.
        assert!(allowed("action.setBadgeText", &none));
    }

    #[test]
    fn the_call_limit_is_a_number_and_not_a_bare_name() {
        // A name that the prelude does not define makes every call throw a
        // ReferenceError, and no `chrome.*` call ever reaches the browser.
        let script = prelude(&spec(&["storage"]));
        assert!(script.contains(&format!("url.length > {MAX_CALL_CHARS}")));
        assert!(
            !script.contains("MAX_CALL_CHARS"),
            "the limit is written into the script, not named"
        );
    }

    #[test]
    fn i18n_is_always_there_and_its_messages_travel_with_the_prelude() {
        let script = prelude(&spec(&[]));
        assert!(script.contains("i18n.getMessage"));
        assert!(script.contains("i18n.getUILanguage"));
        assert!(script.contains("i18n.getAcceptLanguages"));
        assert!(script.contains("\"en_US\""), "the locale is embedded");
        assert!(script.contains("extname"), "the messages are embedded");
        // A missing key gives an empty string, as in Chrome.
        assert!(script.contains("return \"\";"));
    }

    #[test]
    fn scripting_comes_only_with_its_permission() {
        let without = prelude(&spec(&["tabs"]));
        assert!(!without.contains("chrome.scripting"));
        let with = prelude(&spec(&["scripting"]));
        assert!(with.contains("scripting.executeScript"));
        assert!(with.contains("scripting.insertCSS"));
        assert!(with.contains("scripting.removeCSS"));
        assert!(permitted(
            "scripting.executeScript",
            &["scripting".to_string()],
            false
        ));
        assert!(!permitted(
            "scripting.executeScript",
            &["tabs".to_string()],
            false
        ));
    }

    #[test]
    fn storage_session_shares_the_storage_permission() {
        let script = prelude(&spec(&["storage"]));
        assert!(script.contains("storage.session"));
        assert!(script.contains("storage.session.clear"));
        assert!(permitted(
            "storage.session.get",
            &["storage".to_string()],
            false
        ));
        assert!(!prelude(&spec(&[])).contains("storage.session"));
    }

    #[test]
    fn the_permissions_namespace_needs_no_permission() {
        let script = prelude(&spec(&[]));
        assert!(script.contains("chrome.permissions"));
        assert!(script.contains("permissions.contains"));
        assert!(permitted("permissions.contains", &[], false));
        // G7.2: Chrome asks for host access, not `tabs`, for these three.
        assert!(permitted("tabs.query", &[], false));
        assert!(permitted("tabs.get", &[], false));
        assert!(permitted("tabs.sendMessage", &[], false));
        assert!(!permitted("tabs.create", &[], false));
        assert!(permitted("permissions.request", &[], false));
    }

    #[test]
    fn the_system_locale_is_a_language_tag() {
        let locale = system_locale();
        assert!(!locale.is_empty());
        assert!(locale.len() >= 2);
        assert!(!locale.contains('.'), "the encoding is removed: {locale}");
    }

    #[test]
    fn a_hundred_percent_encoded_request_id_is_decoded() {
        let encoded = "%7B%22api%22%3A%22tabs.query%22%2C%22args%22%3A%5B%5D%7D";
        let url = format!("foxium-ext://api/{ID}/a%20b?t={TOKEN}&args={encoded}");
        let call = parse_bridge_url(&url).expect("parses");
        assert_eq!(call.request_id, "a b");
        assert!(
            parse_bridge_url(&format!("foxium-ext://api/{ID}/a%zz?t={TOKEN}&args={encoded}")).is_none()
        );
    }
}
