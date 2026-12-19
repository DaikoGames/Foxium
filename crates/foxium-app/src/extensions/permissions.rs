//! G6.5: the permissions of one installed extension.
//!
//! Foxium keeps three sets apart, as Chrome and Firefox do:
//!
//! - **required API permissions**, from `permissions` in the manifest. They are
//!   granted at installation. The user cannot take one away without disabling
//!   the extension;
//! - **required host permissions**, from `host_permissions` (Manifest V3) or
//!   from the host patterns inside `permissions` (Manifest V2);
//! - **optional permissions**, from `optional_permissions` and
//!   `optional_host_permissions`. They exist only when the user says yes, and
//!   the user can take them away again.
//!
//! The registry stores what the user approved. The manifest stores what the
//! extension may ask for. This module joins the two, answers
//! `permissions.contains` and `permissions.getAll`, and decides what `request`
//! and `remove` may change. It reads no file and holds no state, so each rule
//! can be tested on its own.
//!
//! A request is never granted here. [`Grants::additions`] answers what a request
//! would add; the caller must ask the user first.

use serde_json::Value;

use crate::extensions::manifest;

/// The most names one request may carry.
pub const MAX_ITEMS: usize = 32;
/// The longest name or host pattern one request may carry.
pub const MAX_NAME_CHARS: usize = 256;

/// What one `permissions.*` call asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    /// API permissions, such as `storage` or `tabs`.
    pub permissions: Vec<String>,
    /// Host patterns, such as `https://example.com/*` or `<all_urls>`.
    pub origins: Vec<String>,
}

impl Request {
    /// Reads `{ "permissions": [...], "origins": [...] }`.
    ///
    /// Both fields are optional and an absent field means "none". A field of
    /// another type, a name that is empty or too long, and a name that is not a
    /// string are refused, so a script cannot smuggle a structure through.
    pub fn parse(value: &Value) -> Result<Self, String> {
        let Some(object) = value.as_object() else {
            return Err(
                "a permission request must be an object with `permissions` and/or `origins`"
                    .to_string(),
            );
        };
        for key in object.keys() {
            if key != "permissions" && key != "origins" {
                return Err(format!("a permission request has no field {key:?}"));
            }
        }
        Ok(Self {
            permissions: names(object.get("permissions"), "permissions")?,
            origins: names(object.get("origins"), "origins")?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.permissions.is_empty() && self.origins.is_empty()
    }

    /// The whole request as one `permissions` object, the shape every answer and
    /// every event uses.
    pub fn to_value(&self) -> Value {
        serde_json::json!({
            "permissions": self.permissions,
            "origins": self.origins,
        })
    }

    /// The names joined for a message: `"storage", "tabs"`.
    pub fn label(&self) -> String {
        let mut all = self.permissions.clone();
        all.extend(self.origins.iter().cloned());
        all.iter()
            .map(|name| format!("{name:?}"))
            .collect::<Vec<String>>()
            .join(", ")
    }
}

fn names(value: Option<&Value>, field: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Value::Array(list) = value else {
        return Err(format!("`{field}` must be an array of strings"));
    };
    if list.len() > MAX_ITEMS {
        return Err(format!("`{field}` holds more than {MAX_ITEMS} entries"));
    }
    let mut out: Vec<String> = Vec::with_capacity(list.len());
    for item in list {
        let Some(name) = item.as_str() else {
            return Err(format!("`{field}` must hold only strings"));
        };
        if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
            return Err(format!("a name in `{field}` must be 1 to {MAX_NAME_CHARS} characters"));
        }
        if out.iter().any(|known| known == name) {
            continue;
        }
        out.push(name.to_string());
    }
    Ok(out)
}

/// Every permission set of one extension: what it was installed with, what it
/// may ask for, and what the user has approved since.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grants {
    /// Required API permissions.
    pub required: Vec<String>,
    /// Required host patterns.
    pub required_origins: Vec<String>,
    /// API permissions the extension may ask for.
    pub optional: Vec<String>,
    /// Host patterns the extension may ask for.
    pub optional_origins: Vec<String>,
    /// Optional API permissions the user has approved.
    pub granted: Vec<String>,
    /// Optional host patterns the user has approved.
    pub granted_origins: Vec<String>,
}

/// True when the host pattern `pattern` covers `origin` (a scheme, a host and
/// maybe a port, as `permissions.contains` takes it).
fn covers_origin(pattern: &str, origin: &str) -> bool {
    let url = format!("{}/", origin.trim_end_matches('/'));
    manifest::match_pattern(pattern, &url)
}

impl Grants {
    /// The API permissions the extension holds now: the required ones, then the
    /// approved ones, each once.
    pub fn effective(&self) -> Vec<String> {
        join(&self.required, &self.granted)
    }

    /// The host patterns the extension holds now.
    pub fn effective_origins(&self) -> Vec<String> {
        join(&self.required_origins, &self.granted_origins)
    }

    /// What `permissions.getAll` answers.
    pub fn all(&self) -> Value {
        serde_json::json!({
            "permissions": self.effective(),
            "origins": self.effective_origins(),
        })
    }

    /// Whether the extension holds everything in `request`.
    ///
    /// An empty request is true, as in Chrome. A name the extension does not
    /// hold makes it false, including a name this build cannot act on.
    pub fn contains(&self, request: &Request) -> bool {
        let permissions = self.effective();
        let origins = self.effective_origins();
        request
            .permissions
            .iter()
            .all(|name| permissions.iter().any(|have| have == name))
            && request.origins.iter().all(|name| {
                origins
                    .iter()
                    // A held pattern covers the origins it matches: an
                    // extension with `<all_urls>` holds every origin, and
                    // Ruffle's popup asks with the origin of the active tab.
                    .any(|have| have == name || covers_origin(have, name))
            })
    }

    /// What a `request` would add, or why it cannot be asked for.
    ///
    /// A name that is already held is not in the answer: the call changed
    /// nothing for it. A name that is neither required nor optional is an
    /// error, because Chrome and Firefox both refuse to grant a permission the
    /// manifest does not allow the extension to ask for.
    pub fn additions(&self, request: &Request) -> Result<Request, String> {
        let mut missing = Request::default();
        for name in &request.permissions {
            if self.required.contains(name) || self.granted.contains(name) {
                continue;
            }
            if !self.optional.contains(name) {
                return Err(format!(
                    "{name:?} is not an optional permission of this extension, so it cannot be requested"
                ));
            }
            missing.permissions.push(name.clone());
        }
        for origin in &request.origins {
            if self.required_origins.contains(origin) || self.granted_origins.contains(origin) {
                continue;
            }
            if !self.optional_origins.contains(origin) {
                return Err(format!(
                    "{origin:?} is not an optional host permission of this extension, so it cannot be requested"
                ));
            }
            missing.origins.push(origin.clone());
        }
        Ok(missing)
    }

    /// What a `remove` would take away, or why it cannot be removed.
    ///
    /// A required permission cannot be removed: the extension needs it to work,
    /// so the user disables the extension instead. A name the extension does not
    /// hold is skipped, not an error.
    pub fn removals(&self, request: &Request) -> Result<Request, String> {
        let mut gone = Request::default();
        for name in &request.permissions {
            if self.required.contains(name) {
                return Err(format!(
                    "{name:?} is a required permission and cannot be removed"
                ));
            }
            if self.granted.contains(name) {
                gone.permissions.push(name.clone());
            }
        }
        for origin in &request.origins {
            if self.required_origins.contains(origin) {
                return Err(format!(
                    "{origin:?} is a required host permission and cannot be removed"
                ));
            }
            if self.granted_origins.contains(origin) {
                gone.origins.push(origin.clone());
            }
        }
        Ok(gone)
    }
}

fn join(required: &[String], granted: &[String]) -> Vec<String> {
    let mut out: Vec<String> = required.to_vec();
    for name in granted {
        if !out.iter().any(|have| have == name) {
            out.push(name.clone());
        }
    }
    out
}

/// One line in plain words about what an API permission allows.
///
/// The text says what the permission *is*; it never claims what a particular
/// extension does with it. [`crate::views::extensions`] shows it next to the
/// name, so the user can decide.
pub fn describe(name: &str) -> &'static str {
    match name {
        "activeTab" => "Read and change the page you are on, after you click the extension.",
        "alarms" => "Schedule code to run at a set time.",
        "bookmarks" => "Read and change your bookmarks.",
        "clipboardRead" => "Read the clipboard.",
        "clipboardWrite" => "Write to the clipboard.",
        "contentSettings" => "Read and change site settings, such as cookies and images.",
        "contextMenus" => "Add entries to a right-click menu.",
        "cookies" => "Read and change cookies.",
        "debugger" => "Attach to tabs to debug them.",
        "declarativeNetRequest" => "Block or change network requests in the browser.",
        "declarativeNetRequestWithHostAccess" => {
            "Block or change network requests, with access to the sites it may read."
        }
        "declarativeNetRequestFeedback" => "See which network rules of the extension matched.",
        "downloads" => "Read and change your download history, and start downloads.",
        "geolocation" => "Read your location.",
        "history" => "Read and change your browsing history.",
        "identity" => "Read the signed-in account of the browser.",
        "idle" => "Find out when the computer is idle.",
        "management" => "Read and change installed extensions.",
        "nativeMessaging" => "Talk to a program outside the browser.",
        "notifications" => "Show desktop notifications.",
        "power" => "Keep the screen or the computer awake.",
        "privacy" => "Read and change privacy settings.",
        "proxy" => "Read and change the proxy settings.",
        "scripting" => "Run code it brings inside pages, at its own choice.",
        "search" => "Use the browser's search engine.",
        "sessions" => "Read the tabs and windows you closed.",
        "storage" => "Keep data of its own between visits.",
        "tabGroups" => "Read and change tab groups.",
        "tabs" => "See the title, address and state of your tabs, and open, close and change them.",
        "topSites" => "Read the pages you visit most.",
        "unlimitedStorage" => "Keep more data than the usual limit allows.",
        "webNavigation" => "Watch the browser move between pages.",
        "webRequest" => "Watch the network requests of pages.",
        "webRequestBlocking" => "Block the network requests of pages.",
        _ => "This build cannot say what this permission allows.",
    }
}

/// One line in plain words about a host permission.
pub fn describe_origin(origin: &str) -> String {
    if origin == "<all_urls>" || origin == "*://*/*" {
        return "Read and change all your data on all websites.".to_string();
    }
    format!("Read and change data on pages that match {origin}.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn grants() -> Grants {
        Grants {
            required: vec!["storage".into()],
            required_origins: vec!["https://example.com/*".into()],
            optional: vec!["tabs".into(), "notifications".into()],
            optional_origins: vec!["<all_urls>".into()],
            granted: Vec::new(),
            granted_origins: Vec::new(),
        }
    }

    #[test]
    fn a_request_reads_both_lists_and_refuses_the_rest() {
        let request = Request::parse(&json!({
            "permissions": ["tabs", "tabs"],
            "origins": ["<all_urls>"]
        }))
        .expect("a valid request");
        assert_eq!(request.permissions, vec!["tabs"]);
        assert_eq!(request.origins, vec!["<all_urls>"]);
        assert!(!request.is_empty());

        for bad in [
            json!(null),
            json!(4),
            json!("storage"),
            json!({ "permissions": "storage" }),
            json!({ "permissions": [4] }),
            json!({ "permissions": [""] }),
            json!({ "hosts": ["https://example.com/*"] }),
            json!({ "origins": { "a": 1 } }),
        ] {
            assert!(Request::parse(&bad).is_err(), "{bad} must be refused");
        }
        assert!(Request::parse(&json!({})).expect("empty").is_empty());
    }

    #[test]
    fn contains_sees_the_required_and_the_approved_only() {
        let mut grants = grants();
        assert!(grants.contains(&Request::parse(&json!({})).unwrap()));
        assert!(
            grants.contains(&Request::parse(&json!({ "permissions": ["storage"] })).unwrap())
        );
        assert!(!grants.contains(&Request::parse(&json!({ "permissions": ["tabs"] })).unwrap()));
        assert!(
            !grants.contains(
                &Request::parse(&json!({ "permissions": ["storage", "bookmarks"] })).unwrap()
            )
        );
        assert!(grants.contains(
            &Request::parse(&json!({ "origins": ["https://example.com/*"] })).unwrap()
        ));
        assert!(!grants.contains(&Request::parse(&json!({ "origins": ["<all_urls>"] })).unwrap()));

        // After the user approves `tabs`, it is held; `bookmarks` still is not.
        grants.granted.push("tabs".into());
        assert_eq!(grants.effective(), vec!["storage", "tabs"]);
        assert!(grants.contains(&Request::parse(&json!({ "permissions": ["tabs"] })).unwrap()));
        assert!(
            !grants.contains(&Request::parse(&json!({ "permissions": ["notifications"] })).unwrap())
        );
        assert_eq!(
            grants.all(),
            json!({ "permissions": ["storage", "tabs"], "origins": ["https://example.com/*"] })
        );
    }

    #[test]
    fn a_request_may_only_add_what_the_manifest_offers() {
        let grants = grants();
        let missing = grants
            .additions(&Request::parse(&json!({ "permissions": ["tabs"], "origins": ["<all_urls>"] })).unwrap())
            .expect("an optional request");
        assert_eq!(missing.permissions, vec!["tabs"]);
        assert_eq!(missing.origins, vec!["<all_urls>"]);

        // Already held: nothing to add.
        let none = grants
            .additions(&Request::parse(&json!({ "permissions": ["storage"] })).unwrap())
            .expect("a required name");
        assert!(none.is_empty());

        // Required but not optional to ask for; still fine as "already held".
        for bad in [
            json!({ "permissions": ["bookmarks"] }),
            json!({ "permissions": ["tabs", "bookmarks"] }),
            json!({ "origins": ["https://other.example/*"] }),
        ] {
            let error = grants
                .additions(&Request::parse(&bad).unwrap())
                .expect_err(&format!("{bad} must be refused"));
            assert!(error.contains("cannot be requested"), "{error}");
        }
    }

    #[test]
    fn a_required_permission_cannot_be_removed() {
        let mut grants = grants();
        grants.granted = vec!["tabs".into()];
        grants.granted_origins = vec!["<all_urls>".into()];

        let gone = grants
            .removals(&Request::parse(&json!({ "permissions": ["tabs"], "origins": ["<all_urls>"] })).unwrap())
            .expect("a removable request");
        assert_eq!(gone.permissions, vec!["tabs"]);
        assert_eq!(gone.origins, vec!["<all_urls>"]);

        // A name it does not hold is skipped, as in Chrome.
        assert!(
            grants
                .removals(&Request::parse(&json!({ "permissions": ["notifications"] })).unwrap())
                .expect("nothing to remove")
                .is_empty()
        );

        for bad in [
            json!({ "permissions": ["storage"] }),
            json!({ "origins": ["https://example.com/*"] }),
        ] {
            let error = grants
                .removals(&Request::parse(&bad).unwrap())
                .expect_err("a required name must be refused");
            assert!(error.contains("cannot be removed"), "{error}");
        }
    }

    #[test]
    fn every_supported_permission_has_a_description() {
        for name in crate::extensions::manifest::SUPPORTED_PERMISSIONS {
            assert!(
                !describe(name).contains("cannot say"),
                "{name} needs a description"
            );
        }
        assert!(describe("bookmarks").contains("bookmarks"));
        assert!(describe("not-a-permission").contains("cannot say"));
        assert_eq!(
            describe_origin("<all_urls>"),
            "Read and change all your data on all websites."
        );
        assert!(describe_origin("https://example.com/*").contains("https://example.com/*"));
    }

    #[test]
    fn a_host_pattern_covers_the_origins_it_matches() {
        let grants = Grants {
            required: Vec::new(),
            required_origins: vec!["<all_urls>".into()],
            optional: Vec::new(),
            optional_origins: Vec::new(),
            granted: Vec::new(),
            granted_origins: Vec::new(),
        };
        let request = Request::parse(&json!({ "origins": ["http://127.0.0.1:8799"] })).unwrap();
        assert!(grants.contains(&request), "<all_urls> holds any origin");
        let request = Request::parse(&json!({ "origins": ["https://example.com/*"] })).unwrap();
        let narrow = Grants {
            required_origins: vec!["https://example.com/*".into()],
            ..grants
        };
        assert!(narrow.contains(&request));
        let other = Request::parse(&json!({ "origins": ["https://other.test"] })).unwrap();
        assert!(!narrow.contains(&other));
    }

    #[test]
    fn a_label_names_every_item() {
        let request = Request::parse(&json!({
            "permissions": ["tabs"],
            "origins": ["<all_urls>"]
        }))
        .unwrap();
        assert_eq!(request.label(), "\"tabs\", \"<all_urls>\"");
    }
}
