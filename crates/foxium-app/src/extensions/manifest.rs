//! Extension manifests: the Manifest V2 and V3 subset Foxium understands.
//!
//! A manifest is a JSON document with a fixed shape. This module parses it,
//! checks the parts Foxium relies on, and answers the question the injection
//! path asks: "does this content script run on this URL?".
//!
//! G5.1 extends the G5 parser so that real extensions from two stores load:
//!
//! - Manifest V3, the format the Chrome Web Store serves;
//! - Manifest V2, which addons.mozilla.org still serves for many extensions.
//!
//! The differences that matter are normalised here, once, so the rest of the
//! browser sees one shape:
//!
//! - Manifest V2 lists host patterns inside `permissions`; they are moved to
//!   `host_permissions`, as Chromium does internally,
//! - `browser_action` (V2) is the same thing as `action` (V3),
//! - `applications.gecko.id` (legacy) is the same thing as
//!   `browser_specific_settings.gecko.id`.
//!
//! Fields Foxium does not use are kept when they are cheap to keep (icons,
//! popup, web accessible resources) and otherwise ignored. Unknown permissions
//! are reported by [`compatible`], so the Extension Manager shows what will not
//! work instead of hiding it.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

/// Largest `manifest.json` Foxium reads.
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// Permissions this build enforces. Anything else is reported, not honoured.
pub const SUPPORTED_PERMISSIONS: [&str; 11] = [
    "storage",
    "tabs",
    "activeTab",
    "notifications",
    "scripting",
    // G7.2 browser integration services.
    "contextMenus",
    "alarms",
    "webRequest",
    "declarativeNetRequest",
    "declarativeNetRequestWithHostAccess",
    "declarativeNetRequestFeedback",
];

/// Top-level manifest fields this build reads.
const READ_FIELDS: [&str; 23] = [
    "manifest_version",
    "name",
    "version",
    "description",
    "default_locale",
    "permissions",
    "host_permissions",
    "optional_permissions",
    "optional_host_permissions",
    "content_scripts",
    "background",
    "background_page",
    "icons",
    "action",
    "browser_action",
    "page_action",
    "browser_specific_settings",
    "applications",
    "web_accessible_resources",
    "options_ui",
    "options_page",
    "commands",
    "declarative_net_request",
];

/// Top-level fields that describe the package and need no support from the
/// browser. They are accepted and never reported.
const INERT_FIELDS: [&str; 8] = [
    "homepage_url",
    "author",
    "short_name",
    "minimum_chrome_version",
    "update_url",
    "key",
    "version_name",
    "offline_enabled",
];

/// A parsed `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// 2 or 3.
    pub manifest_version: u32,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: Option<String>,
    /// `author`: the developer a Chrome or Firefox package names. G7.1 shows it
    /// in the extension information window when the manifest has it.
    #[serde(default)]
    pub author: Option<String>,
    /// `default_locale`, when the extension ships `_locales` messages.
    #[serde(default)]
    pub default_locale: Option<String>,
    /// API permissions only; host patterns are in `host_permissions`.
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub host_permissions: Vec<String>,
    #[serde(default)]
    pub optional_permissions: Vec<String>,
    #[serde(default)]
    pub content_scripts: Vec<ContentScript>,
    #[serde(default)]
    pub background: Option<Background>,
    /// Icon size ("16", "48", …) to a path inside the extension.
    #[serde(default)]
    pub icons: BTreeMap<String, String>,
    /// `action` or `browser_action`.
    #[serde(default)]
    pub action: Option<Action>,
    /// The Firefox identity, from `browser_specific_settings` or `applications`.
    #[serde(default)]
    pub browser_specific_settings: Option<Gecko>,
    /// Resource paths, flattened from either manifest shape.
    #[serde(default)]
    pub web_accessible_resources: Vec<String>,
    /// `options_ui` (V3 and V2) or the Manifest V2 `options_page`.
    #[serde(default)]
    pub options_page: Option<OptionsPage>,
    /// `commands`: named shortcuts and their suggested keys. G7.2 binds the
    /// keys that do not collide with a Foxium shortcut.
    #[serde(default)]
    pub commands: BTreeMap<String, Command>,
    /// G7.2: true when the button came from `page_action` and not from `action`
    /// or `browser_action`. A page action is shown per tab, on request.
    #[serde(default)]
    pub page_action: bool,
    /// G7.2: the static network rule sets of the package.
    #[serde(default)]
    pub declarative_net_request: Option<NetworkRequest>,
    /// Host patterns the user may grant later.
    #[serde(default)]
    pub optional_host_permissions: Vec<String>,
    /// Manifest fields this build cannot act on, each with its reason. Filled
    /// by [`parse`], so the Extension Manager can show them instead of hiding
    /// them.
    #[serde(default)]
    pub unsupported: Vec<String>,
}

/// An options page, from `options_ui` or `options_page`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionsPage {
    /// A path inside the extension.
    pub page: String,
    /// `options_ui.open_in_tab`; a Manifest V2 `options_page` is always a tab.
    pub open_in_tab: bool,
}

/// One `commands` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    #[serde(default)]
    pub description: Option<String>,
    /// The key the manifest suggests, as written: `Ctrl+Shift+Y`.
    #[serde(default)]
    pub suggested_key: Option<String>,
    /// True for `_execute_action`, the one command Foxium could run without a
    /// background script.
    #[serde(default)]
    pub opens_action: bool,
}

/// G8 M13: the JavaScript world a content script runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ScriptWorld {
    #[default]
    #[serde(rename = "ISOLATED")]
    Isolated,
    #[serde(rename = "MAIN")]
    Main,
}

impl ScriptWorld {
    pub fn parse(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("ISOLATED") {
            Some(Self::Isolated)
        } else if text.eq_ignore_ascii_case("MAIN") {
            Some(Self::Main)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Isolated => "ISOLATED",
            Self::Main => "MAIN",
        }
    }
}

/// One `content_scripts` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentScript {
    pub matches: Vec<String>,
    #[serde(default)]
    pub exclude_matches: Vec<String>,
    #[serde(default)]
    pub exclude_glob: Option<String>,
    #[serde(default)]
    pub js: Vec<String>,
    #[serde(default)]
    pub css: Vec<String>,
    #[serde(default)]
    pub run_at: RunAt,
    /// Firefox and Chrome both default this to false.
    #[serde(default)]
    pub all_frames: bool,
    /// G8 M13: Chrome's `world` field; isolated by default.
    #[serde(default)]
    pub world: ScriptWorld,
}

/// When a content script runs. `document_idle` is treated like `document_end`
/// with a short delay; Servo 0.8 has no idle callback for user scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunAt {
    DocumentStart,
    #[default]
    DocumentEnd,
    DocumentIdle,
}

/// One `background` entry. Manifest V2 scripts and pages run in a background
/// context; a Manifest V3 service worker runs in the worker context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Background {
    #[serde(default)]
    pub scripts: Vec<String>,
    /// Manifest V2 `background.page`, or the top-level `background_page`.
    #[serde(default)]
    pub page: Option<String>,
    /// Manifest V3 `background.service_worker`.
    #[serde(default)]
    pub service_worker: Option<String>,
}

/// `action` (V3) or `browser_action` (V2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    #[serde(default)]
    pub default_popup: Option<String>,
    #[serde(default)]
    pub default_title: Option<String>,
    #[serde(default)]
    pub default_icon: BTreeMap<String, String>,
}

/// `declarative_net_request`: the static rule sets of a package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkRequest {
    #[serde(default)]
    pub rule_resources: Vec<RuleResource>,
}

/// One `rule_resources` entry: a JSON file of rules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleResource {
    #[serde(default)]
    pub id: String,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    #[serde(default)]
    pub path: String,
}

fn enabled_by_default() -> bool {
    true
}

/// The Firefox add-on identity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gecko {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub strict_min_version: Option<String>,
}

/// `{ "gecko": { … } }`, the wrapper both keys use.
#[derive(Debug, Deserialize)]
struct RawSettings {
    #[serde(default)]
    gecko: Option<Gecko>,
}

/// Why a manifest was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// The file is larger than [`MAX_MANIFEST_BYTES`].
    TooLarge,
    /// The file could not be read.
    Io(String),
    /// The JSON does not have the shape of a manifest.
    Json(String),
    /// `manifest_version` is neither 2 nor 3.
    UnsupportedVersion(u32),
    /// The manifest has the right shape but a value Foxium refuses.
    Invalid(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(
                formatter,
                "manifest.json is larger than {} bytes",
                MAX_MANIFEST_BYTES
            ),
            Self::Io(message) => write!(formatter, "cannot read manifest.json: {message}"),
            Self::Json(message) => write!(formatter, "manifest.json is not valid: {message}"),
            Self::UnsupportedVersion(version) => write!(
                formatter,
                "manifest_version {version} is not supported (only 2 and 3)"
            ),
            Self::Invalid(message) => write!(formatter, "manifest.json is invalid: {message}"),
        }
    }
}

impl std::error::Error for ManifestError {}

/// A manifest path may start with `/`; it then means "from the extension root",
/// as in Chromium and Firefox. Store packages use it (uBlock Origin lists
/// `/js/vapi.js`). The leading slash is removed here, once, so every later step
/// sees a path relative to the extension directory.
fn root_relative(path: &str) -> String {
    path.strip_prefix('/').unwrap_or(path).to_string()
}

/// Removes the leading `/` from every path a manifest can hold.
fn normalise_paths(raw: &mut Raw) {
    for script in &mut raw.content_scripts {
        for path in script.js.iter_mut().chain(script.css.iter_mut()) {
            *path = root_relative(path);
        }
    }
    if let Some(background) = &mut raw.background {
        for path in &mut background.scripts {
            *path = root_relative(path);
        }
        if let Some(page) = &mut background.page {
            *page = root_relative(page);
        }
        if let Some(worker) = &mut background.service_worker {
            *worker = root_relative(worker);
        }
    }
    if let Some(page) = &mut raw.background_page {
        *page = root_relative(page);
    }
    if let Some(options) = &mut raw.options_ui
        && let Some(page) = &mut options.page
    {
        *page = root_relative(page);
    }
    if let Some(page) = &mut raw.options_page {
        *page = root_relative(page);
    }
    for path in raw.icons.values_mut() {
        *path = root_relative(path);
    }
    for action in [
        &mut raw.action,
        &mut raw.browser_action,
        &mut raw.page_action,
    ]
    .into_iter()
    .flatten()
    {
        for path in action.default_icon.values_mut() {
            *path = root_relative(path);
        }
        if let Some(popup) = &mut action.default_popup {
            *popup = root_relative(popup);
        }
    }
}

/// The document as written, before the V2/V3 differences are removed.
#[derive(Debug, Deserialize)]
struct Raw {
    manifest_version: u32,
    name: Option<String>,
    version: Option<String>,
    /// G7.1: the developer the package names. Inert for behaviour, shown in the
    /// information window.
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    default_locale: Option<String>,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    host_permissions: Vec<String>,
    #[serde(default)]
    optional_permissions: Vec<String>,
    #[serde(default)]
    content_scripts: Vec<ContentScript>,
    #[serde(default)]
    background: Option<Background>,
    /// Manifest V2 puts the background page at the top level.
    #[serde(default)]
    background_page: Option<String>,
    #[serde(default)]
    icons: BTreeMap<String, String>,
    #[serde(default)]
    action: Option<Action>,
    #[serde(default)]
    browser_action: Option<Action>,
    #[serde(default)]
    browser_specific_settings: Option<RawSettings>,
    #[serde(default)]
    applications: Option<RawSettings>,
    /// Both shapes: an array of strings, or an array of objects with
    /// `resources`.
    #[serde(default)]
    web_accessible_resources: Option<Value>,
    /// Firefox's `page_action`, the same thing as `action` for an extension
    /// that shows a toolbar button.
    #[serde(default)]
    page_action: Option<Action>,
    #[serde(default)]
    options_ui: Option<RawOptions>,
    #[serde(default)]
    options_page: Option<String>,
    #[serde(default)]
    commands: BTreeMap<String, RawCommand>,
    #[serde(default)]
    optional_host_permissions: Vec<String>,
    #[serde(default)]
    declarative_net_request: Option<NetworkRequest>,
}

/// `options_ui` as written.
#[derive(Debug, Deserialize)]
struct RawOptions {
    #[serde(default)]
    page: Option<String>,
    #[serde(default)]
    open_in_tab: bool,
}

/// One `commands` entry as written.
#[derive(Debug, Deserialize)]
struct RawCommand {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    suggested_key: Option<RawKey>,
}

#[derive(Debug, Deserialize)]
struct RawKey {
    #[serde(default)]
    default: Option<String>,
}

/// Parses and checks one manifest document.
pub fn parse(text: &str) -> Result<Manifest, ManifestError> {
    if text.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    let mut raw: Raw =
        serde_json::from_str(text).map_err(|error| ManifestError::Json(error.to_string()))?;
    normalise_paths(&mut raw);
    if raw.manifest_version != 2 && raw.manifest_version != 3 {
        return Err(ManifestError::UnsupportedVersion(raw.manifest_version));
    }
    let name = raw.name.unwrap_or_default();
    if name.trim().is_empty() || name.chars().count() > 64 {
        return Err(ManifestError::Invalid(
            "name must be 1 to 64 characters".into(),
        ));
    }
    let version = raw.version.unwrap_or_default();
    if !version_is_valid(&version) {
        return Err(ManifestError::Invalid(format!(
            "version {version:?} is not a dotted number"
        )));
    }
    if let Some(description) = &raw.description
        && description.chars().count() > 256
    {
        return Err(ManifestError::Invalid(
            "description must be at most 256 characters".into(),
        ));
    }

    // Manifest V2 mixes host patterns into `permissions`. Move them out.
    let mut permissions = Vec::new();
    let mut host_permissions = raw.host_permissions;
    for permission in raw.permissions {
        if raw.manifest_version == 2 && looks_like_host_permission(&permission) {
            host_permissions.push(permission);
        } else {
            permissions.push(permission);
        }
    }
    for pattern in &host_permissions {
        check_pattern(pattern)?;
    }
    for settings in [&raw.browser_specific_settings, &raw.applications] {
        if let Some(gecko) = settings
            .as_ref()
            .and_then(|settings| settings.gecko.as_ref())
            && let Some(id) = &gecko.id
        {
            check_gecko_id(id)?;
        }
    }

    for script in &raw.content_scripts {
        if script.matches.is_empty() {
            return Err(ManifestError::Invalid(
                "a content script needs at least one match pattern".into(),
            ));
        }
        if script.js.is_empty() && script.css.is_empty() {
            return Err(ManifestError::Invalid(
                "a content script needs a js or css file".into(),
            ));
        }
        for pattern in &script.matches {
            check_pattern(pattern)?;
        }
        for pattern in &script.exclude_matches {
            check_pattern(pattern)?;
        }
        for path in &script.js {
            check_script(path, "js", ".js")?;
        }
        for path in &script.css {
            check_script(path, "css", ".css")?;
        }
    }

    let background = match raw.background {
        Some(mut background) => {
            if background.page.is_none() {
                background.page = raw.background_page;
            }
            for path in &background.scripts {
                check_script(path, "background script", ".js")?;
            }
            if let Some(page) = &background.page {
                check_script(page, "background page", ".html")?;
            }
            if let Some(worker) = &background.service_worker {
                check_script(worker, "background service worker", ".js")?;
            }
            Some(background)
        }
        None => raw.background_page.map(|page| Background {
            scripts: Vec::new(),
            page: Some(page),
            service_worker: None,
        }),
    };
    if let Some(background) = &background
        && let Some(page) = &background.page
    {
        check_script(page, "background page", ".html")?;
    }

    for path in raw.icons.values() {
        check_file(path, "icon")?;
    }
    // A page action keeps its own visibility: it belongs to one tab and is
    // shown on request, unlike a global action.
    let page_action = raw.page_action.is_some()
        && raw.action.is_none()
        && raw.browser_action.is_none();
    let action = raw.action.or(raw.browser_action).or(raw.page_action);
    if let Some(action) = &action {
        for path in action.default_icon.values() {
            check_file(path, "action icon")?;
        }
        if let Some(popup) = &action.default_popup {
            check_script(popup, "action popup", ".html")?;
        }
    }

    // `options_ui` wins over `options_page`, as in Chromium, and a V2
    // `options_page` always opens in a tab.
    let options_page = match (raw.options_ui, raw.options_page) {
        (Some(options), _) => options.page.map(|page| OptionsPage {
            page,
            open_in_tab: options.open_in_tab,
        }),
        (None, Some(page)) => Some(OptionsPage {
            page,
            open_in_tab: true,
        }),
        (None, None) => None,
    };
    if let Some(options) = &options_page {
        check_script(&options.page, "options page", ".html")?;
    }

    let mut commands = BTreeMap::new();
    for (name, command) in raw.commands {
        if name.is_empty() || name.len() > 64 {
            return Err(ManifestError::Invalid(
                "a command needs a name of 1 to 64 characters".into(),
            ));
        }
        commands.insert(
            name.clone(),
            Command {
                description: command.description,
                suggested_key: command.suggested_key.and_then(|key| key.default),
                opens_action: name == "_execute_action",
            },
        );
    }

    for pattern in &raw.optional_host_permissions {
        check_pattern(pattern)?;
    }

    // G7.2: a static rule set must name a JSON file inside the package.
    if let Some(request) = &raw.declarative_net_request {
        for resource in &request.rule_resources {
            if resource.id.is_empty() || resource.id.len() > 64 {
                return Err(ManifestError::Invalid(
                    "a rule set needs an id of 1 to 64 characters".into(),
                ));
            }
            if !path_is_safe(&resource.path) || !resource.path.ends_with(".json") {
                return Err(ManifestError::Invalid(format!(
                    "rule set path {:?} must be a relative .json path",
                    resource.path
                )));
            }
        }
    }

    let browser_specific_settings = raw
        .browser_specific_settings
        .and_then(|settings| settings.gecko)
        .or_else(|| raw.applications.and_then(|settings| settings.gecko));

    Ok(Manifest {
        manifest_version: raw.manifest_version,
        name,
        version,
        author: raw.author.clone(),
        description: raw.description,
        default_locale: raw.default_locale,
        permissions,
        host_permissions,
        optional_permissions: raw.optional_permissions,
        content_scripts: raw.content_scripts,
        background,
        icons: raw.icons,
        action,
        browser_specific_settings,
        web_accessible_resources: raw
            .web_accessible_resources
            .map(|value| flatten_resources(&value))
            .unwrap_or_default(),
        options_page,
        commands,
        page_action,
        declarative_net_request: raw.declarative_net_request,
        optional_host_permissions: raw.optional_host_permissions,
        unsupported: unsupported_fields(text),
    })
}

/// Reads `directory/manifest.json` and parses it.
pub fn read_from(directory: &Path) -> Result<Manifest, ManifestError> {
    let path = directory.join("manifest.json");
    let metadata = std::fs::metadata(&path)
        .map_err(|error| ManifestError::Io(format!("{}: {error}", path.display())))?;
    if metadata.len() > MAX_MANIFEST_BYTES as u64 {
        return Err(ManifestError::TooLarge);
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|error| ManifestError::Io(format!("{}: {error}", path.display())))?;
    let mut manifest = parse(&text)?;
    localise(&mut manifest, directory);
    Ok(manifest)
}

/// Largest `_locales/<locale>/messages.json` Foxium reads.
pub const MAX_MESSAGES_BYTES: usize = 256 * 1024;

/// Replaces `__MSG_key__` placeholders with the text of
/// `_locales/<locale>/messages.json`, as Chrome and Firefox do.
///
/// Chrome Web Store packages name themselves this way and keep the real text
/// in the locale files, so without this the manager shows a raw
/// `__MSG_extName__`. The name, the description and the action title are the
/// fields Foxium displays. A key that no message file defines keeps its
/// placeholder, which is also what Chrome shows for a broken package.
pub fn localise(manifest: &mut Manifest, root: &Path) {
    let locale = manifest.default_locale.clone();
    let mut targets: Vec<&mut String> = vec![&mut manifest.name];
    if let Some(description) = manifest.description.as_mut() {
        targets.push(description);
    }
    if let Some(title) = manifest
        .action
        .as_mut()
        .and_then(|action| action.default_title.as_mut())
    {
        targets.push(title);
    }
    if !targets.iter().any(|text| has_placeholder(text)) {
        return;
    }
    let table = messages(root, locale.as_deref());
    if table.is_empty() {
        return;
    }
    for text in targets {
        replace_placeholders(text, &table);
    }
}

/// The messages of the most specific locale file that can be read.
///
/// Chrome tries the default locale, then its language, then `en`. Foxium does
/// the same and stops at the first file that yields a message, so a package
/// with no `_locales` directory is not an error.
pub fn messages(root: &Path, locale: Option<&str>) -> BTreeMap<String, String> {
    let mut locales: Vec<String> = Vec::new();
    if let Some(locale) = locale {
        if path_is_safe(locale) {
            locales.push(locale.to_string());
            if let Some((language, _)) = locale.split_once('_')
                && !language.is_empty()
                && path_is_safe(language)
            {
                locales.push(language.to_string());
            }
        }
    }
    for fallback in ["en", "en_US"] {
        if !locales.iter().any(|known| known == fallback) {
            locales.push(fallback.to_string());
        }
    }
    for locale in locales {
        let path = root.join("_locales").join(&locale).join("messages.json");
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.len() > MAX_MESSAGES_BYTES as u64 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let table = parse_messages(&text);
        if !table.is_empty() {
            return table;
        }
    }
    BTreeMap::new()
}

/// `{ "key": { "message": "text" } }`, with keys in lower case.
fn parse_messages(text: &str) -> BTreeMap<String, String> {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return BTreeMap::new();
    };
    let Some(object) = value.as_object() else {
        return BTreeMap::new();
    };
    let mut table = BTreeMap::new();
    for (key, entry) in object {
        let Some(message) = entry.get("message").and_then(Value::as_str) else {
            continue;
        };
        let message = message.trim();
        if message.is_empty() {
            continue;
        }
        table.insert(key.to_ascii_lowercase(), message.to_string());
    }
    table
}

fn has_placeholder(text: &str) -> bool {
    text.to_ascii_uppercase().contains("__MSG_")
}

/// Replaces every `__MSG_key__`, in any letter case, that the table defines.
fn replace_placeholders(text: &mut String, table: &BTreeMap<String, String>) {
    const OPEN: &str = "__MSG_";
    const CLOSE: &str = "__";
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(start) = rest.to_ascii_uppercase().find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let Some(end) = after.find(CLOSE) else {
            break;
        };
        let key = &after[..end];
        out.push_str(&rest[..start]);
        match table.get(&key.to_ascii_lowercase()) {
            Some(message) => out.push_str(message),
            None => out.push_str(&rest[start..start + OPEN.len() + end + CLOSE.len()]),
        }
        rest = &after[end + CLOSE.len()..];
    }
    out.push_str(rest);
    *text = out;
}

/// Reads and parses `manifest.json` from bytes, as it arrives inside an
/// archive. Used by the XPI reader.
pub fn parse_bytes(bytes: &[u8]) -> Result<Manifest, ManifestError> {
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|error| ManifestError::Json(format!("manifest.json is not UTF-8: {error}")))?;
    parse(&text)
}

/// Whether this build can load the manifest, plus one warning per part that it
/// cannot honour. A warning is not an error: the extension still installs and
/// its content scripts still run.
pub fn compatible(manifest: &Manifest) -> (bool, Vec<String>) {
    let mut warnings = Vec::new();
    let supported = manifest.manifest_version == 2 || manifest.manifest_version == 3;
    if manifest.manifest_version == 2 {
        warnings.push(
            "Manifest V2 is deprecated in Chrome but still used by Firefox; Foxium runs its content scripts."
                .into(),
        );
    } else if !supported {
        warnings.push(format!(
            "Manifest version {} is not supported.",
            manifest.manifest_version
        ));
    }
    for permission in &manifest.permissions {
        if !SUPPORTED_PERMISSIONS.contains(&permission.as_str()) {
            warnings.push(format!(
                "Permission \"{permission}\" is not supported and is ignored."
            ));
        }
    }
    if let Some(background) = &manifest.background {
        if background.service_worker.is_some() {
            // G8 Update 3: the service worker runs in a worker context. It has
            // no DOM, as a worker has none; no warning is needed for that.
        } else if background.page.is_some() && background.scripts.is_empty() {
            // G6.4 made background scripts run. A background *page* is still
            // only its scripts: there is no HTML document behind them.
            warnings.push(
                "Its background page runs its scripts, but it has no HTML document: no DOM and no `document` object."
                    .into(),
            );
        }
    }
    // G7 made an options page a real document, and G7.2 binds the commands, so
    // neither is a warning any more. A command whose key collides with a
    // Foxium shortcut is reported by the window when it binds the keys.
    // G6.5: optional permissions are granted in the Extension Manager or by
    // `permissions.request`, so they need no warning here. A permission this
    // build cannot honour is still reported above.
    warnings.extend(manifest.unsupported.iter().cloned());
    (supported, warnings)
}

/// Names every top-level manifest field this build neither reads nor can
/// ignore without a word. The package still installs; the Extension Manager
/// shows the list, so a field is never silently accepted.
fn unsupported_fields(text: &str) -> Vec<String> {
    let Ok(document) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(object) = document.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in object.keys() {
        if READ_FIELDS.contains(&key.as_str()) || INERT_FIELDS.contains(&key.as_str()) {
            continue;
        }
        out.push(format!(
            "The manifest field \"{key}\" is not supported and is ignored."
        ));
    }
    out.sort();
    out
}

/// A relative path inside an extension directory.
///
/// Absolute paths, `..`, backslashes and colons are refused, so an archive can
/// never write outside its own directory.
pub fn path_is_safe(path: &str) -> bool {
    if path.is_empty() || path.len() > 255 {
        return false;
    }
    if path.starts_with('/') || path.contains('\\') || path.contains(':') {
        return false;
    }
    path.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// True when a permission entry is a host pattern and not an API name.
///
/// Manifest V2 keeps both in one list; this is how they are told apart.
pub fn looks_like_host_permission(entry: &str) -> bool {
    entry == "<all_urls>" || entry.contains("://")
}

/// True when `pattern` covers `url`.
///
/// Syntax: `<scheme>://<host><path>`, as in Chromium.
///
/// - the scheme is `*` (http and https), `http`, `https`, `file`, `ftp`, `ws`
///   or `wss`;
/// - the host is `*`, `*.example.com` (the domain and every subdomain) or a
///   literal host, optionally with `:port`; a pattern without a port matches
///   every port;
/// - the path is a glob: `*` matches any run of characters, including `/`.
///
/// `http://*/*` covers http URLs only; `*://*/*` covers http and https, as in
/// Chromium, and `<all_urls>` means the same. Store packages often list
/// `file:///*`; the pattern is accepted and kept, but it can only match a
/// `file:` page, which Foxium does not show, so nothing is injected into local
/// files. About, data and blob URLs never match.
pub fn match_pattern(pattern: &str, url: &str) -> bool {
    let Ok(pattern) = Pattern::parse(pattern) else {
        return false;
    };
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    pattern.matches(&url)
}

/// True when `pattern` is a match pattern this build can evaluate.
pub fn valid_pattern(pattern: &str) -> bool {
    pattern == "<all_urls>" || Pattern::parse(pattern).is_ok()
}

/// True when any pattern covers `url`.
pub fn matches_any(patterns: &[String], url: &str) -> bool {
    patterns.iter().any(|pattern| match_pattern(pattern, url))
}

/// True when `script` covers `url` and no exclusion is in the way.
pub fn runs_on(script: &ContentScript, url: &str) -> bool {
    if excluded(script, url) {
        return false;
    }
    matches_any(&script.matches, url)
}

/// True when `script` excludes `url` by `exclude_matches` or `exclude_glob`.
pub fn excluded(script: &ContentScript, url: &str) -> bool {
    if matches_any(&script.exclude_matches, url) {
        return true;
    }
    match &script.exclude_glob {
        Some(glob) => glob_matches(glob, url),
        None => false,
    }
}

/// The resource list of either `web_accessible_resources` shape.
fn flatten_resources(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(items) = value.as_array() else {
        return out;
    };
    for item in items {
        match item {
            Value::String(path) => out.push(root_relative(path)),
            Value::Object(map) => {
                if let Some(Value::Array(resources)) = map.get("resources") {
                    out.extend(
                        resources
                            .iter()
                            .filter_map(|resource| resource.as_str().map(root_relative)),
                    );
                }
            }
            _ => {}
        }
    }
    out
}

/// Version validation. Chrome wants one to four dot-separated integers;
/// Firefox also allows a letter suffix (`1.2.3b1`), so that is accepted too.
fn version_is_valid(version: &str) -> bool {
    if version.is_empty() || version.len() > 64 {
        return false;
    }
    let parts: Vec<&str> = version.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return false;
    }
    parts.iter().all(|part| {
        !part.is_empty()
            && part.len() <= 16
            && part.starts_with(|character: char| character.is_ascii_digit())
            && part
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
    })
}

fn check_pattern(pattern: &str) -> Result<(), ManifestError> {
    if pattern == "<all_urls>" {
        return Ok(());
    }
    Pattern::parse(pattern)
        .map(|_| ())
        .map_err(|reason| ManifestError::Invalid(format!("match pattern {pattern:?}: {reason}")))
}

fn check_gecko_id(id: &str) -> Result<(), ManifestError> {
    if id.is_empty() || id.len() > 255 || id.chars().any(|character| character.is_whitespace()) {
        return Err(ManifestError::Invalid(format!(
            "add-on id {id:?} is not valid"
        )));
    }
    Ok(())
}

fn check_script(path: &str, what: &str, extension: &str) -> Result<(), ManifestError> {
    if !path_is_safe(path) {
        return Err(ManifestError::Invalid(format!(
            "{what} path {path:?} must be a relative path inside the extension"
        )));
    }
    if !path.ends_with(extension) {
        return Err(ManifestError::Invalid(format!(
            "{what} path {path:?} must end in {extension}"
        )));
    }
    Ok(())
}

fn check_file(path: &str, what: &str) -> Result<(), ManifestError> {
    if !path_is_safe(path) {
        return Err(ManifestError::Invalid(format!(
            "{what} path {path:?} must be a relative path inside the extension"
        )));
    }
    Ok(())
}

/// One parsed match pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pattern {
    scheme: Scheme,
    host: Host,
    port: Option<u16>,
    path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Scheme {
    /// `*` and `<all_urls>`: http and https pages, as in Chromium.
    Both,
    /// One name from the scheme list, lowercased.
    Named(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Host {
    Any,
    Suffix(String),
    Literal(String),
}

impl Pattern {
    fn parse(pattern: &str) -> Result<Self, String> {
        // `<all_urls>` is Chromium's shorthand for every http and https page.
        let pattern = if pattern == "<all_urls>" {
            "*://*/*"
        } else {
            pattern
        };
        let (scheme, rest) = pattern
            .split_once("://")
            .ok_or_else(|| "expected <scheme>://<host><path>".to_string())?;
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "*" => Scheme::Both,
            named @ ("http" | "https" | "file" | "ftp" | "ws" | "wss") => {
                Scheme::Named(named.to_string())
            }
            other => {
                return Err(format!(
                    "scheme {other:?} is not one of *, http, https, file, ftp, ws or wss"
                ));
            }
        };

        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => return Err("the pattern needs a path that starts with /".into()),
        };
        // `file:///*` has no host: a local file has none either.
        if authority.is_empty() && scheme != Scheme::Named("file".to_string()) {
            return Err("the host is empty".into());
        }
        if path.is_empty() || !path.starts_with('/') {
            return Err("the path must start with /".into());
        }

        let (host_part, port_part) = split_port(authority)?;
        let host = if host_part == "*" {
            Host::Any
        } else if let Some(suffix) = host_part.strip_prefix("*.") {
            if suffix.is_empty() || suffix.contains('*') {
                return Err(format!("host {host_part:?} is not a valid wildcard host"));
            }
            Host::Suffix(suffix.to_ascii_lowercase())
        } else {
            if host_part.contains('*') {
                return Err(format!(
                    "host {host_part:?} may only use * as the whole host or as a *."
                ));
            }
            Host::Literal(host_part.to_ascii_lowercase())
        };

        Ok(Self {
            scheme,
            host,
            port: port_part,
            path: path.to_string(),
        })
    }

    fn matches(&self, url: &Url) -> bool {
        let scheme_matches = match &self.scheme {
            Scheme::Both => matches!(url.scheme(), "http" | "https"),
            Scheme::Named(named) => url.scheme() == named,
        };
        if !scheme_matches {
            return false;
        }
        // A `file:` URL has no host; a pattern without one (`file:///*`) has
        // an empty host and matches it.
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let host_matches = match &self.host {
            Host::Any => true,
            Host::Suffix(suffix) => host == *suffix || host.ends_with(&format!(".{suffix}")),
            Host::Literal(literal) => host == *literal,
        };
        if !host_matches {
            return false;
        }
        if let Some(port) = self.port
            && url.port_or_known_default() != Some(port)
        {
            return false;
        }

        let mut target = url.path().to_string();
        if let Some(query) = url.query() {
            target.push('?');
            target.push_str(query);
        }
        glob_matches(&self.path, &target)
    }
}

/// Splits `host:port` into its parts. A missing port is `None`.
fn split_port(authority: &str) -> Result<(&str, Option<u16>), String> {
    // IPv6 literals are not part of the subset Foxium supports.
    if authority.starts_with('[') || authority.contains('[') {
        return Err("IPv6 hosts are not supported in match patterns".into());
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => {
            if host.is_empty() {
                return Err("the host is empty".into());
            }
            if port.is_empty() || !port.chars().all(|character| character.is_ascii_digit()) {
                return Err(format!("port {port:?} is not a number"));
            }
            let port: u16 = port
                .parse()
                .map_err(|_| format!("port {port:?} is out of range"))?;
            Ok((host, Some(port)))
        }
        None => Ok((authority, None)),
    }
}

/// Glob match where `*` matches any run of characters, including `/`.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut resume) = (None, 0usize);

    while t < text.len() {
        if p < pattern.len() && (pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            resume = t;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            resume += 1;
            t = resume;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"{
        "manifest_version": 3,
        "name": "Page Modifier",
        "version": "1.2.3",
        "description": "Changes a page and adds a label.",
        "permissions": ["storage", "tabs"],
        "host_permissions": ["http://127.0.0.1:8790/*"],
        "content_scripts": [
            {
                "matches": ["http://127.0.0.1:8790/*"],
                "js": ["content.js"],
                "css": ["style.css"],
                "run_at": "document_start"
            }
        ],
        "background": {"scripts": ["background.js"]},
        "icons": {"16": "icon.png"},
        "action": {"default_title": "x"}
    }"#;

    /// A Manifest V2 Firefox add-on, as addons.mozilla.org serves many of them.
    const FIREFOX_V2: &str = r#"{
        "manifest_version": 2,
        "name": "Firefox Add-on",
        "version": "2.1",
        "description": "A Manifest V2 extension.",
        "author": "Example Developer",
        "browser_specific_settings": {"gecko": {"id": "sample@example.org", "strict_min_version": "109.0"}},
        "permissions": ["storage", "*://*.example.org/*", "<all_urls>"],
        "browser_action": {"default_title": "Popup", "default_popup": "popup.html", "default_icon": {"48": "icon48.png"}},
        "background": {"scripts": ["background.js"]},
        "content_scripts": [
            {
                "matches": ["*://*.example.org/*"],
                "exclude_matches": ["*://admin.example.org/*"],
                "js": ["content.js"],
                "all_frames": true
            }
        ]
    }"#;

    /// A package that names itself through `_locales`, as Chrome Web Store
    /// packages do.
    const LOCALISED: &str = r#"{
        "manifest_version": 3,
        "name": "__MSG_extName__",
        "version": "1.0.0",
        "description": "__MSG_extDescription__",
        "default_locale": "en",
        "action": {"default_title": "__MSG_actionTitle__"}
    }"#;

    fn scratch(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "foxium-manifest-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a scratch directory can be made");
        path
    }

    fn write_localised(root: &Path, manifest: &str, locale: &str, messages: &str) {
        std::fs::write(root.join("manifest.json"), manifest).unwrap();
        let directory = root.join("_locales").join(locale);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("messages.json"), messages).unwrap();
    }

    #[test]
    fn a_name_from_the_locale_file_replaces_its_placeholder() {
        let root = scratch("localised");
        write_localised(
            &root,
            LOCALISED,
            "en",
            r#"{
                "extName": {"message": "uBlock Origin Lite"},
                "extDescription": {"message": "A content blocker."},
                "actionTitle": {"message": "uBlock Lite"}
            }"#,
        );
        let manifest = read_from(&root).expect("the localised manifest is valid");
        assert_eq!(manifest.name, "uBlock Origin Lite");
        assert_eq!(manifest.description.as_deref(), Some("A content blocker."));
        assert_eq!(
            manifest
                .action
                .as_ref()
                .and_then(|action| action.default_title.as_deref()),
            Some("uBlock Lite")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_default_locale_wins_and_a_missing_key_keeps_its_placeholder() {
        let root = scratch("german");
        write_localised(
            &root,
            &LOCALISED.replace("\"en\"", "\"de\""),
            "de",
            r#"{"extName": {"message": "Werbeblocker"}}"#,
        );
        let manifest = read_from(&root).expect("the localised manifest is valid");
        assert_eq!(manifest.name, "Werbeblocker");
        assert_eq!(
            manifest.description.as_deref(),
            Some("__MSG_extDescription__")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_manifest_without_locale_files_keeps_its_placeholder() {
        let root = scratch("nolocale");
        std::fs::write(root.join("manifest.json"), LOCALISED).unwrap();
        let manifest = read_from(&root).expect("the manifest is valid on its own");
        assert_eq!(manifest.name, "__MSG_extName__");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// G7.1: the developer the package names reaches the information window.
    #[test]
    fn the_author_of_a_package_is_kept() {
        let manifest = parse(FIREFOX_V2).expect("a Firefox MV2 manifest is valid");
        assert_eq!(manifest.author.as_deref(), Some("Example Developer"));
        let without = parse(FULL).expect("the fixture manifest is valid");
        assert_eq!(without.author, None);
        // `author` stays an inert field: naming a developer adds no warning.
        assert!(manifest
            .unsupported
            .iter()
            .all(|field| !field.starts_with("author")));
    }

    fn a_full_manifest_parses_and_keeps_its_known_fields() {
        let manifest = parse(FULL).expect("the fixture manifest is valid");
        assert_eq!(manifest.manifest_version, 3);
        assert_eq!(manifest.name, "Page Modifier");
        assert_eq!(manifest.version, "1.2.3");
        assert_eq!(
            manifest.description.as_deref(),
            Some("Changes a page and adds a label.")
        );
        assert_eq!(manifest.permissions, vec!["storage", "tabs"]);
        assert_eq!(manifest.host_permissions, vec!["http://127.0.0.1:8790/*"]);
        assert_eq!(manifest.content_scripts.len(), 1);
        let script = &manifest.content_scripts[0];
        assert_eq!(script.js, vec!["content.js"]);
        assert_eq!(script.css, vec!["style.css"]);
        assert_eq!(script.run_at, RunAt::DocumentStart);
        assert!(!script.all_frames);
        assert_eq!(
            manifest
                .background
                .as_ref()
                .map(|background| &background.scripts),
            Some(&vec!["background.js".to_string()])
        );
        assert_eq!(
            manifest.icons.get("16").map(String::as_str),
            Some("icon.png")
        );
        assert_eq!(
            manifest
                .action
                .as_ref()
                .and_then(|action| action.default_title.as_deref()),
            Some("x")
        );
        // Unknown top-level fields are ignored, not refused.
        assert!(
            parse(r#"{"manifest_version":3,"name":"x","version":"1","update_url":"x"}"#).is_ok()
        );
    }

    #[test]
    fn run_at_defaults_to_document_end() {
        let manifest = parse(
            r#"{"manifest_version":3,"name":"x","version":"1",
                "content_scripts":[{"matches":["http://*/*"],"js":["a.js"]}]}"#,
        )
        .expect("valid");
        assert_eq!(manifest.content_scripts[0].run_at, RunAt::DocumentEnd);
    }

    #[test]
    fn manifest_v2_is_accepted_with_a_warning() {
        let manifest = parse(FIREFOX_V2).expect("a Firefox MV2 manifest is valid");
        assert_eq!(manifest.manifest_version, 2);
        assert_eq!(
            manifest
                .browser_specific_settings
                .as_ref()
                .and_then(|gecko| gecko.id.as_deref()),
            Some("sample@example.org")
        );
        // Host patterns leave `permissions`, API names stay.
        assert_eq!(manifest.permissions, vec!["storage"]);
        assert_eq!(
            manifest.host_permissions,
            vec!["*://*.example.org/*", "<all_urls>"]
        );
        // `browser_action` is `action`.
        let action = manifest.action.as_ref().expect("the browser action parses");
        assert_eq!(action.default_popup.as_deref(), Some("popup.html"));
        assert_eq!(
            action.default_icon.get("48").map(String::as_str),
            Some("icon48.png")
        );
        // `all_frames` and `exclude_matches` parse.
        assert!(manifest.content_scripts[0].all_frames);
        assert_eq!(
            manifest.content_scripts[0].exclude_matches,
            vec!["*://admin.example.org/*"]
        );

        let (supported, warnings) = compatible(&manifest);
        assert!(supported);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("Manifest V2"))
        );
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("all_frames")),
            "all_frames is honoured since Update 5: {warnings:?}"
        );
        assert_eq!(manifest.content_scripts[0].world, ScriptWorld::Isolated);
        // G6.4 made background scripts run, so a V2 background is no longer a
        // warning of its own. An MV3 worker still is, and so is a background
        // page without a document.
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("Background pages do not run")),
            "{warnings:?}"
        );
    }

    #[test]
    fn an_unknown_manifest_version_is_refused() {
        let error = parse(r#"{"manifest_version":1,"name":"x","version":"1"}"#).unwrap_err();
        assert_eq!(error, ManifestError::UnsupportedVersion(1));
        assert!(error.to_string().contains("manifest_version 1"));
    }

    #[test]
    fn a_bad_version_string_is_refused() {
        for version in ["", "1.2.3.4.5", "abc", "1..2", "1.2.x"] {
            let text = format!(r#"{{"manifest_version":3,"name":"x","version":"{version}"}}"#);
            let error = parse(&text).expect_err(&format!("version {version:?} must fail"));
            assert!(
                matches!(error, ManifestError::Invalid(_)),
                "version {version:?} gave {error:?}"
            );
        }
        for version in ["1", "1.0", "0.0.1", "12.34.5678", "1.2.3b1"] {
            let text = format!(r#"{{"manifest_version":3,"name":"x","version":"{version}"}}"#);
            assert!(parse(&text).is_ok(), "version {version:?} must pass");
        }
    }

    #[test]
    fn an_empty_or_oversized_name_is_refused() {
        assert!(parse(r#"{"manifest_version":3,"name":"  ","version":"1"}"#).is_err());
        let long = "x".repeat(65);
        let text = format!(r#"{{"manifest_version":3,"name":"{long}","version":"1"}}"#);
        assert!(parse(&text).is_err());
    }

    #[test]
    fn unsafe_script_paths_are_refused() {
        for path in [
            "../x.js",
            "//abs.js",
            "a\\b.js",
            "",
            "a/b/../../c.js",
            "C:x.js",
        ] {
            // The path goes in through serde_json, so a backslash is a real
            // backslash in the document and not a JSON escape.
            let quoted = serde_json::to_string(path).expect("a string serialises");
            let text = format!(
                r#"{{"manifest_version":3,"name":"x","version":"1",
                    "content_scripts":[{{"matches":["http://*/*"],"js":[{quoted}]}}]}}"#
            );
            assert!(
                parse(&text).is_err(),
                "the script path {path:?} must be refused"
            );
        }
        for path in ["content.js", "scripts/a.js", "a.b.js"] {
            assert!(path_is_safe(path), "{path:?} must be safe");
        }
    }

    #[test]
    fn an_unsafe_popup_or_icon_path_is_refused() {
        let popup = r#"{"manifest_version":3,"name":"x","version":"1",
            "action":{"default_popup":"../x.html"}}"#;
        assert!(
            parse(popup).is_err(),
            "a popup outside the extension must fail"
        );
        let icon = r#"{"manifest_version":3,"name":"x","version":"1",
            "icons":{"16":"../../etc/passwd"}}"#;
        assert!(
            parse(icon).is_err(),
            "an icon outside the extension must fail"
        );
        let ok = r#"{"manifest_version":3,"name":"x","version":"1",
            "action":{"default_popup":"popup.html","default_icon":{"16":"img/icon16.png"}},
            "icons":{"48":"img/icon48.png"}}"#;
        assert!(parse(ok).is_ok());
    }

    #[test]
    fn a_content_script_needs_matches_and_a_file() {
        let no_matches = r#"{"manifest_version":3,"name":"x","version":"1",
            "content_scripts":[{"matches":[],"js":["a.js"]}]}"#;
        assert!(parse(no_matches).is_err());
        let no_files = r#"{"manifest_version":3,"name":"x","version":"1",
            "content_scripts":[{"matches":["http://*/*"]}]}"#;
        assert!(parse(no_files).is_err());
    }

    #[test]
    fn a_bad_match_pattern_is_refused_at_parse_time() {
        for pattern in ["example.com/*", "http://*", "gopher://*/*", "http:///x"] {
            let text = format!(
                r#"{{"manifest_version":3,"name":"x","version":"1",
                    "content_scripts":[{{"matches":["{pattern}"],"js":["a.js"]}}]}}"#
            );
            assert!(parse(&text).is_err(), "pattern {pattern:?} must be refused");
        }
        assert!(match_pattern(
            "http://127.0.0.1:8790/*",
            "http://127.0.0.1:8790/a.html"
        ));
    }

    #[test]
    fn store_packages_may_list_file_and_ftp_patterns() {
        // uBlock Origin lists "file:///*". The manifest must load, and the
        // pattern must not widen a web pattern into local files.
        let text = r#"{"manifest_version":2,"name":"x","version":"1",
            "content_scripts":[{"matches":["*://*/*","file:///*","ftp://*/*"],"js":["a.js"]}]}"#;
        let manifest = parse(text).expect("a package with file and ftp patterns loads");
        let script = &manifest.content_scripts[0];
        assert!(runs_on(script, "https://example.com/page"));
        assert!(runs_on(script, "file:///home/user/page.html"));
        assert!(!match_pattern("*://*/*", "file:///home/user/page.html"));
        assert!(!match_pattern("<all_urls>", "file:///home/user/page.html"));
        assert!(match_pattern("wss://example.com/*", "wss://example.com/socket"));
    }

    #[test]
    fn a_leading_slash_path_is_relative_to_the_extension_root() {
        let text = r#"{"manifest_version":2,"name":"x","version":"1",
            "icons":{"16":"/img/icon16.png"},
            "content_scripts":[{"matches":["http://*/*"],"js":["/js/vapi.js"],"css":["/css/a.css"]}]}"#;
        let manifest = parse(text).expect("a package with root-relative paths loads");
        assert_eq!(manifest.content_scripts[0].js, vec!["js/vapi.js"]);
        assert_eq!(manifest.content_scripts[0].css, vec!["css/a.css"]);
        assert_eq!(manifest.icons.get("16"), Some(&"img/icon16.png".to_string()));
        // Two slashes would leave an absolute path behind, so it is still refused.
        let bad = r#"{"manifest_version":3,"name":"x","version":"1",
            "content_scripts":[{"matches":["http://*/*"],"js":["//js/a.js"]}]}"#;
        assert!(parse(bad).is_err());
    }

    #[test]
    fn unsupported_permissions_warn_but_still_parse() {
        let manifest = parse(
            r#"{"manifest_version":3,"name":"x","version":"1",
                "permissions":["storage","bookmarks","tabs"]}"#,
        )
        .expect("valid");
        let (supported, warnings) = compatible(&manifest);
        assert!(supported);
        // One warning for the unsupported permission. `tabs` alone lets an
        // extension read the URL of every tab, the same as in Chrome, so it
        // adds no warning of its own.
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings.iter().any(|warning| warning.contains("bookmarks")));
        assert!(!warnings.iter().any(|warning| warning.contains("tabs")));
    }

    #[test]
    fn a_notifications_permission_is_supported() {
        let manifest = parse(
            r#"{"manifest_version":3,"name":"x","version":"1",
                "permissions":["notifications"]}"#,
        )
        .expect("valid");
        let (_, warnings) = compatible(&manifest);
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
    }

    #[test]
    fn web_accessible_resources_takes_both_shapes() {
        let legacy = r#"{"manifest_version":2,"name":"x","version":"1",
            "web_accessible_resources":["img/logo.png","css/*.css"]}"#;
        assert_eq!(
            parse(legacy).expect("valid").web_accessible_resources,
            vec!["img/logo.png", "css/*.css"]
        );
        let modern = r#"{"manifest_version":3,"name":"x","version":"1",
            "web_accessible_resources":[{"resources":["a.js"],"matches":["https://*/*"]}]}"#;
        assert_eq!(
            parse(modern).expect("valid").web_accessible_resources,
            vec!["a.js"]
        );
    }

    #[test]
    fn the_legacy_applications_key_gives_the_gecko_id() {
        let manifest = parse(
            r#"{"manifest_version":2,"name":"x","version":"1",
                "applications":{"gecko":{"id":"legacy@example.net"}}}"#,
        )
        .expect("valid");
        assert_eq!(
            manifest
                .browser_specific_settings
                .as_ref()
                .and_then(|gecko| gecko.id.as_deref()),
            Some("legacy@example.net")
        );
    }

    #[test]
    fn the_mv2_top_level_background_page_parses() {
        let manifest =
            parse(r#"{"manifest_version":2,"name":"x","version":"1","background_page":"bg.html"}"#)
                .expect("valid");
        assert_eq!(
            manifest
                .background
                .as_ref()
                .and_then(|background| background.page.as_deref()),
            Some("bg.html")
        );
        let (_, warnings) = compatible(&manifest);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("no HTML document")),
            "a background page without a document is reported: {warnings:?}"
        );
    }

    #[test]
    fn a_content_script_world_parses_main_and_defaults_to_isolated() {
        let manifest = parse(
            r#"{"manifest_version":3,"name":"Worlds","version":"1.0.0",
                "content_scripts":[
                  {"matches":["http://*/*"],"js":["iso.js"]},
                  {"matches":["http://*/*"],"js":["main.js"],"world":"MAIN"}]}"#,
        )
        .expect("valid manifest");
        assert_eq!(manifest.content_scripts[0].world, ScriptWorld::Isolated);
        assert_eq!(manifest.content_scripts[1].world, ScriptWorld::Main);
        assert_eq!(ScriptWorld::parse("main"), Some(ScriptWorld::Main));
        assert_eq!(ScriptWorld::Main.as_str(), "MAIN");
        assert_eq!(ScriptWorld::Isolated.as_str(), "ISOLATED");
        assert_eq!(ScriptWorld::parse("DENO"), None);
    }

    #[test]
    fn exclude_matches_and_exclude_glob_stop_a_match() {
        let script = parse(FIREFOX_V2).expect("valid").content_scripts.remove(0);
        assert!(runs_on(&script, "https://www.example.org/page"));
        // The scheme-less `*` host pattern still covers https.
        assert!(!runs_on(&script, "https://admin.example.org/page"));
        assert!(!runs_on(&script, "https://other.com/"));

        let globbed = ContentScript {
            matches: vec!["<all_urls>".into()],
            exclude_matches: Vec::new(),
            exclude_glob: Some("*/private/*".into()),
            js: vec!["a.js".into()],
            css: Vec::new(),
            run_at: RunAt::DocumentEnd,
            all_frames: false,
            world: ScriptWorld::Isolated,
        };
        assert!(!runs_on(&globbed, "https://example.com/private/x"));
        assert!(runs_on(&globbed, "https://example.com/public/x"));
    }

    #[test]
    fn looks_like_host_permission_tells_the_two_kinds_apart() {
        for entry in [
            "<all_urls>",
            "*://*/*",
            "https://example.com/*",
            "http://127.0.0.1:8790/*",
        ] {
            assert!(
                looks_like_host_permission(entry),
                "{entry:?} is a host pattern"
            );
        }
        for entry in [
            "storage",
            "tabs",
            "activeTab",
            "notifications",
            "webRequest",
        ] {
            assert!(
                !looks_like_host_permission(entry),
                "{entry:?} is an API name"
            );
        }
    }

    #[test]
    fn options_ui_options_page_page_action_and_commands_parse() {
        let manifest = parse(
            r#"{"manifest_version":3,"name":"x","version":"1",
                "options_ui":{"page":"settings.html","open_in_tab":true},
                "page_action":{"default_popup":"popup.html"},
                "commands":{
                    "_execute_action":{"suggested_key":{"default":"Ctrl+Shift+Y"}},
                    "toggle":{"description":"Toggle the panel"}
                },
                "optional_host_permissions":["https://example.com/*"]}"#,
        )
        .expect("a manifest with an options page and commands loads");
        let options = manifest.options_page.as_ref().expect("the options page");
        assert_eq!(options.page, "settings.html");
        assert!(options.open_in_tab);
        // `page_action` is the action, as `browser_action` is, and keeps its
        // own per-tab visibility.
        assert_eq!(
            manifest
                .action
                .as_ref()
                .and_then(|action| action.default_popup.as_deref()),
            Some("popup.html")
        );
        assert!(manifest.page_action);
        let command = manifest.commands.get("_execute_action").expect("the command");
        assert_eq!(command.suggested_key.as_deref(), Some("Ctrl+Shift+Y"));
        assert!(command.opens_action);
        assert!(!manifest.commands["toggle"].opens_action);
        assert_eq!(
            manifest.optional_host_permissions,
            vec!["https://example.com/*"]
        );
        // G7 and G7.2 made an options page and a shortcut real, so neither is
        // a warning any more.
        let (_, warnings) = compatible(&manifest);
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("options page") || warning.contains("shortcut")),
            "warnings: {warnings:?}"
        );
    }

    #[test]
    fn a_manifest_v2_options_page_opens_in_a_tab() {
        let manifest = parse(
            r#"{"manifest_version":2,"name":"x","version":"1","options_page":"options.html"}"#,
        )
        .expect("valid");
        let options = manifest.options_page.as_ref().expect("the options page");
        assert_eq!(options.page, "options.html");
        assert!(options.open_in_tab);
        // An options page outside the extension is refused.
        let bad = r#"{"manifest_version":3,"name":"x","version":"1",
            "options_ui":{"page":"../outside.html"}}"#;
        assert!(parse(bad).is_err());
    }

    #[test]
    fn a_manifest_field_foxium_cannot_use_is_named() {
        let manifest = parse(
            r#"{"manifest_version":3,"name":"x","version":"1",
                "declarative_net_request":{"rule_resources":[]},
                "side_panel":{"default_path":"side.html"},
                "chrome_url_overrides":{"newtab":"newtab.html"},
                "homepage_url":"https://example.com/"}"#,
        )
        .expect("an unsupported field does not stop the install");
        // G7.2 reads the network rule sets, so that field is no longer named.
        assert!(
            !manifest
                .unsupported
                .iter()
                .any(|field| field.contains("declarative_net_request")),
            "unsupported: {:?}",
            manifest.unsupported
        );
        assert!(manifest
            .unsupported
            .iter()
            .any(|field| field.contains("chrome_url_overrides")));
        assert!(manifest.unsupported.iter().any(|field| field.contains("side_panel")));
        // A package description field is not a problem.
        assert!(!manifest.unsupported.iter().any(|field| field.contains("homepage_url")));
        let (_, warnings) = compatible(&manifest);
        assert!(!warnings.iter().any(|warning| warning.contains("declarative_net_request")));
    }

    #[test]
    fn a_static_network_rule_set_is_read_and_checked() {
        let manifest = parse(
            r#"{"manifest_version":3,"name":"x","version":"1",
                "permissions":["declarativeNetRequest"],
                "declarative_net_request":{"rule_resources":[
                    {"id":"main","enabled":true,"path":"rules/main.json"},
                    {"id":"off","enabled":false,"path":"rules/off.json"}
                ]}}"#,
        )
        .expect("the rule sets parse");
        let request = manifest.declarative_net_request.as_ref().expect("rules");
        assert_eq!(request.rule_resources.len(), 2);
        assert!(request.rule_resources[0].enabled);
        assert!(!request.rule_resources[1].enabled);
        assert!(!manifest.page_action);
        let (_, warnings) = compatible(&manifest);
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("declarativeNetRequest")),
            "warnings: {warnings:?}"
        );
        // A rule file outside the package is refused.
        let bad = r#"{"manifest_version":3,"name":"x","version":"1",
            "declarative_net_request":{"rule_resources":[{"id":"a","path":"../rules.json"}]}}"#;
        assert!(parse(bad).is_err());
    }

    #[test]
    fn a_manifest_v3_service_worker_is_read_and_reported() {
        let manifest = parse(
            r#"{"manifest_version":3,"name":"x","version":"1",
                "background":{"service_worker":"worker.js"}}"#,
        )
        .expect("valid");
        assert_eq!(
            manifest
                .background
                .as_ref()
                .and_then(|background| background.service_worker.as_deref()),
            Some("worker.js")
        );
        let (_, warnings) = compatible(&manifest);
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.contains("service worker")),
            "a supported worker needs no warning: {warnings:?}"
        );
        // A worker outside the extension is refused.
        assert!(
            parse(
                r#"{"manifest_version":3,"name":"x","version":"1",
                    "background":{"service_worker":"../worker.js"}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn a_pattern_matches_the_expected_urls() {
        // Exact host and path.
        assert!(match_pattern(
            "http://127.0.0.1:8790/*",
            "http://127.0.0.1:8790/alpha.html"
        ));
        assert!(!match_pattern(
            "http://127.0.0.1:8790/*",
            "http://127.0.0.1:8791/alpha.html"
        ));
        // Any host, both schemes.
        assert!(match_pattern("*://*/*", "http://example.com/"));
        assert!(match_pattern("*://*/*", "https://example.com/a/b"));
        // Scheme-specific patterns do not cross over.
        assert!(!match_pattern(
            "http://example.com/*",
            "https://example.com/"
        ));
        assert!(match_pattern(
            "https://example.com/*",
            "https://example.com/"
        ));
        // Subdomains.
        assert!(match_pattern(
            "http://*.example.com/*",
            "http://example.com/"
        ));
        assert!(match_pattern(
            "http://*.example.com/*",
            "http://a.example.com/"
        ));
        assert!(match_pattern(
            "https://*.example.com/*",
            "https://deep.a.example.com/x"
        ));
        assert!(!match_pattern(
            "http://*.example.com/*",
            "http://other.com/"
        ));
        assert!(!match_pattern(
            "http://*.example.com/*",
            "http://example.com.evil.com/"
        ));
        // Ports: without a port any port matches, with a port only that one.
        assert!(match_pattern(
            "http://127.0.0.1/*",
            "http://127.0.0.1:8790/x"
        ));
        assert!(match_pattern("http://127.0.0.1/*", "http://127.0.0.1/x"));
        assert!(match_pattern(
            "http://127.0.0.1:8790/*",
            "http://127.0.0.1:8790/x"
        ));
        assert!(!match_pattern(
            "http://127.0.0.1:8790/*",
            "http://127.0.0.1:8791/x"
        ));
        // Path globs.
        assert!(match_pattern(
            "http://example.com/alpha*",
            "http://example.com/alpha/beta"
        ));
        assert!(!match_pattern(
            "http://example.com/alpha*",
            "http://example.com/beta"
        ));
        // Query strings are part of the target.
        assert!(match_pattern(
            "http://example.com/x*",
            "http://example.com/x?y=1"
        ));
        // No injection into non-web URLs.
        assert!(!match_pattern("*://*/*", "about:blank"));
        assert!(!match_pattern("*://*/*", "data:text/html,hi"));
        assert!(!match_pattern("<all_urls>", "file:///etc/passwd"));
        assert!(match_pattern("<all_urls>", "https://example.com/"));
        // An unparseable pattern never matches.
        assert!(!match_pattern("not a pattern", "https://example.com/"));
    }

    #[test]
    fn matches_any_checks_every_pattern() {
        let patterns = vec![
            "http://127.0.0.1:8790/*".to_string(),
            "https://example.com/*".to_string(),
        ];
        assert!(matches_any(&patterns, "https://example.com/page"));
        assert!(matches_any(&patterns, "http://127.0.0.1:8790/page"));
        assert!(!matches_any(&patterns, "https://other.com/"));
        assert!(!matches_any(&[], "https://example.com/"));
    }

    #[test]
    fn read_from_reads_a_manifest_and_reports_a_missing_one() {
        let root = std::env::temp_dir().join(format!(
            "foxium-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).expect("temp directory");
        std::fs::write(root.join("manifest.json"), FULL).expect("write manifest");
        let manifest = read_from(&root).expect("the manifest reads");
        assert_eq!(manifest.name, "Page Modifier");

        std::fs::remove_file(root.join("manifest.json")).expect("remove manifest");
        let error = read_from(&root).expect_err("a missing manifest is an error");
        assert!(matches!(error, ManifestError::Io(_)), "{error:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn parse_bytes_reads_a_document_from_memory() {
        let manifest = parse_bytes(FIREFOX_V2.as_bytes()).expect("valid");
        assert_eq!(manifest.name, "Firefox Add-on");
        assert!(matches!(
            parse_bytes(&[0xff, 0xfe, 0x00]),
            Err(ManifestError::Json(_))
        ));
    }

    #[test]
    fn an_oversized_manifest_is_refused() {
        let text = format!(
            r#"{{"manifest_version":3,"name":"x","version":"1","description":"{}"}}"#,
            "x".repeat(MAX_MANIFEST_BYTES)
        );
        assert_eq!(parse(&text).unwrap_err(), ManifestError::TooLarge);
    }
}
