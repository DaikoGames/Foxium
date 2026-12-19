//! G5: the extension runtime that lives in the browser process.
//!
//! The registry, the manifests and the ZIP reader are in [`crate::extensions`].
//! This file turns them into running code:
//!
//! - which content script runs in which page, and when,
//! - the per-extension `storage.local` files in the profile,
//! - the error list the Extension Manager shows,
//! - G6.4: the background context of each enabled extension, through
//!   [`runtime::RuntimeManager`], and the storage changes it reports.
//!
//! What it still does **not** do: extension documents (popup, options pages),
//! and web request blocking. Servo 0.8 has no extension host for those. A
//! Manifest V3 service worker runs since G8 Update 3 in a plain worker context
//! (see `docs/EXTENSION_COEXISTENCE.md`); it has no DOM and no `importScripts`.
//! See `docs/M2_G5_EXTENSION_ARCHITECTURE.md` and
//! `docs/G6_4_EXTENSION_RUNTIME.md`.
//!
//! Execution model: a content script is one `evaluate_javascript` call in the
//! page's own JavaScript world, with [`crate::extensions::bridge::prelude`] in
//! front of it. Its browser calls come back through the `foxium-ext://` URL
//! bridge, which [`crate::window`] answers. Permissions are checked here, in
//! the browser process, never in the page.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{Map, Value, json};

use crate::extensions::bridge::{self, ContentScriptSpec};
use crate::extensions::install;
use crate::extensions::integration::{self, Alarm, MenuItem, RegisteredScript};
use crate::extensions::manifest::{self, RunAt};
use crate::extensions::network::{self, NetworkRules};
use crate::extensions::permissions;
use crate::extensions::registry::{self, InstalledExtension, Registry};
use crate::extensions::runtime::{self, BackgroundPlan, Call, RuntimeManager};
use crate::extensions::store::Store;
use crate::extensions::{update, version};
use crate::store::Profile;

/// The storage area a call names: `storage.sync.set` is the sync area and every
/// other storage call is the local one.
fn area_of(api: &str) -> &'static str {
    if api.starts_with("storage.sync.") {
        "sync"
    } else {
        "local"
    }
}

/// True when the installed package is a Firefox add-on (XPI or the Firefox
/// store). Such an extension gets `moz-extension://` and the Xray shim.
fn is_firefox_package(entry: &InstalledExtension) -> bool {
    matches!(
        entry.source,
        crate::extensions::registry::InstallSource::Xpi
    ) || matches!(entry.store, Some(Store::FirefoxAddons))
}

/// One `storage.onChanged` record: the value before and after the write.
fn change_record(old: Option<Value>, new: Option<Value>) -> Value {
    let mut record = serde_json::Map::new();
    if let Some(old) = old {
        record.insert("oldValue".into(), old);
    }
    if let Some(new) = new {
        record.insert("newValue".into(), new);
    }
    Value::Object(record)
}

/// Errors kept for one extension. Oldest go first, so the list stays bounded.
const MAX_ERRORS: usize = 20;
/// The largest amount of script one extension may contribute to one page.
const MAX_SCRIPT_BYTES: usize = 512 * 1024;
/// The largest saved rule or registration file this build reads or writes.
const MAX_STATE_BYTES: usize = 1024 * 1024;

/// Where the persistent dynamic content scripts of an extension live.
fn registered_path(profile: &Profile, extension_id: &str) -> PathBuf {
    profile
        .root()
        .join("extension-dynamic")
        .join(format!("{extension_id}.json"))
}

/// Where the installed version of a service worker is remembered, so a
/// browser restart does not fire install/activate again.
fn worker_marker_path(profile: &Profile, extension_id: &str) -> PathBuf {
    profile
        .root()
        .join("extension-workers")
        .join(format!("{extension_id}.txt"))
}

/// The largest lifecycle marker file this build reads.
const MAX_MARKER_BYTES: u64 = 256;

/// The completed lifecycle version of one extension, if the marker is a small
/// regular file. A damaged or oversized marker is treated as missing, so the
/// lifecycle runs again.
fn read_worker_marker(profile: &Profile, extension_id: &str) -> Option<String> {
    let path = worker_marker_path(profile, extension_id);
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_MARKER_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    Some(text.trim().to_string())
}

/// Where the persistent dynamic network rules of an extension live.
fn network_path(profile: &Profile, extension_id: &str) -> PathBuf {
    profile
        .root()
        .join("extension-network")
        .join(format!("{extension_id}.json"))
}

/// Reads every saved dynamic script of the profile. A damaged file is skipped:
/// a broken save must not stop the browser from starting.
fn load_registered(profile: &Profile) -> HashMap<String, Vec<RegisteredScript>> {
    let mut out = HashMap::new();
    let directory = profile.root().join("extension-dynamic");
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|name| name.to_str()) != Some("json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.len() > MAX_STATE_BYTES as u64 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(items) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(items) = items.as_array() else {
            continue;
        };
        let mut scripts = Vec::new();
        for item in items {
            if let Ok(script) = RegisteredScript::from_json(item) {
                if !scripts
                    .iter()
                    .any(|known: &RegisteredScript| known.id == script.id)
                {
                    scripts.push(script);
                }
            }
        }
        out.insert(id.to_string(), scripts);
    }
    out
}

/// Writes the dynamic scripts of one extension. An empty list removes the
/// file, so a profile holds only what is registered.
fn save_registered(
    profile: &Profile,
    extension_id: &str,
    scripts: &[RegisteredScript],
) -> Result<(), String> {
    let path = registered_path(profile, extension_id);
    if scripts.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    let text = serde_json::to_string(
        &scripts
            .iter()
            .map(RegisteredScript::to_json)
            .collect::<Vec<_>>(),
    )
    .map_err(|error| format!("Foxium: the dynamic scripts cannot be saved: {error}"))?;
    if text.len() > MAX_STATE_BYTES {
        return Err("Foxium: the dynamic scripts are too large to save".into());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Foxium: cannot make {}: {error}", parent.display()))?;
    }
    std::fs::write(&path, text)
        .map_err(|error| format!("Foxium: cannot write {}: {error}", path.display()))
}

/// Reads every saved dynamic network rule set of the profile.
fn load_dynamic_rules(profile: &Profile, rules: &mut NetworkRules) {
    let directory = profile.root().join("extension-network");
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|name| name.to_str()) != Some("json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.len() > MAX_STATE_BYTES as u64 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) {
            rules.load_dynamic(id, &items);
        }
    }
}

/// Writes the dynamic rules of one extension.
fn save_network_rules(
    profile: &Profile,
    extension_id: &str,
    rules: &[Value],
) -> Result<(), String> {
    let path = network_path(profile, extension_id);
    if rules.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    let text = serde_json::to_string(&Value::Array(rules.to_vec()))
        .map_err(|error| format!("Foxium: the network rules cannot be saved: {error}"))?;
    if text.len() > MAX_STATE_BYTES {
        return Err("Foxium: the network rules are too large to save".into());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Foxium: cannot make {}: {error}", parent.display()))?;
    }
    std::fs::write(&path, text)
        .map_err(|error| format!("Foxium: cannot write {}: {error}", path.display()))
}

/// One icon file of the package, if it is inside the package and readable.
fn usable_icon(directory: &Path, path: &str) -> Option<PathBuf> {
    if !manifest::path_is_safe(path) {
        return None;
    }
    let path = directory.join(path);
    path.is_file().then_some(path)
}

/// Runs the installed extensions. One per browser window; it holds no GTK
/// object, so everything here can be tested without a display.
pub struct Extensions {
    registry: RefCell<Registry>,
    profile: Rc<Profile>,
    /// `"<id>: <message>"` lines, newest last.
    errors: RefCell<HashMap<String, Vec<String>>>,
    /// For each tab, the run stages of every extension that already ran in its
    /// current document, and the capability token of the last one. Cleared on
    /// every new document.
    injected: RefCell<HashMap<(u64, u64), HashMap<String, (Vec<RunAt>, String)>>>,
    /// The capability tokens handed out, by token.
    caps: RefCell<HashMap<String, Capability>>,
    /// What an extension set for itself with `action.*`.
    actions: RefCell<HashMap<String, ActionState>>,
    /// `storage.session`: one object per extension, in memory only. It dies
    /// with the browser process, as Chrome's session area does.
    session: RefCell<HashMap<String, Map<String, Value>>>,
    /// The extensions whose manifests declare an `action`.
    declared: RefCell<HashSet<String>>,
    /// Whether changes are written to the profile. The settings switch "Keep
    /// extensions after a restart" turns this off for one session.
    persist: Cell<bool>,
    /// The background contexts of the enabled extensions, G6.4.
    backgrounds: RefCell<RuntimeManager>,
    /// `storage.local` and `storage.sync` changes that the browser still has to
    /// report to the extension's contexts: `(extension id, area, changes)`.
    /// Drained by [`crate::window`].
    changes: RefCell<Vec<(String, String, Value)>>,
    /// G6.5: `permissions.request` calls that wait for the user's answer.
    /// Drained by [`crate::window`], which shows the question.
    prompts: RefCell<Vec<PermissionPrompt>>,
    /// The questions that already have an answer, so a second answer to the
    /// same call changes nothing.
    settled: RefCell<Vec<String>>,
    /// Browser events that happened and that the contexts still must hear:
    /// `(extension id, event, payload)`. Drained by [`crate::window`].
    events: RefCell<Vec<(String, String, Value)>>,
    /// G7.2: the `contextMenus` items of every extension, oldest first. A
    /// menu item belongs to the extension that created it.
    menus: RefCell<Vec<MenuItem>>,
    /// G7.2: the `alarms` of every extension, in memory only.
    alarms: RefCell<HashMap<String, Vec<Alarm>>>,
    /// G7.2: the dynamic content scripts, by extension id.
    registered: RefCell<HashMap<String, Vec<RegisteredScript>>>,
    /// G7.2: the network rules of every extension and the engine list made
    /// from them.
    network: RefCell<NetworkRules>,
    /// The number of the last menu item this browser generated.
    menu_counter: Cell<u64>,
}

/// One capability token. It ties a bridge call to one extension, one tab and
/// one origin, and it dies with the document that received it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Capability {
    extension_id: String,
    tab_id: u64,
    origin: String,
}

/// What the `action` API set for one extension: the toolbar button.
///
/// Every field starts empty and the manifest fills what it declares. The state
/// is per browser run, as Chrome keeps it: a restart shows the manifest again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionState {
    pub badge: String,
    /// A CSS colour, `#rrggbb` or a name. Chrome's default badge is red.
    pub badge_color: String,
    pub title: String,
    /// An icon path inside the extension, set by `action.setIcon`.
    pub icon: Option<String>,
    /// The popup document of the manifest, when it has one.
    pub popup: Option<String>,
    /// True when the button came from `page_action`.
    pub page_action: bool,
    /// True after `action.disable()` with no tab: every tab is disabled.
    pub disabled_all: bool,
    /// The tabs where `action.disable(tabId)` turned the button off.
    pub disabled_tabs: HashSet<u64>,
    /// The tabs where `pageAction.show(tabId)` showed a page action.
    pub page_action_tabs: HashSet<u64>,
}

impl Default for ActionState {
    fn default() -> Self {
        Self {
            badge: String::new(),
            badge_color: "#c0392b".into(),
            title: String::new(),
            icon: None,
            popup: None,
            page_action: false,
            disabled_all: false,
            disabled_tabs: HashSet::new(),
            page_action_tabs: HashSet::new(),
        }
    }
}

/// One toolbar button, as the extension chrome draws it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionButton {
    pub extension_id: String,
    pub name: String,
    /// The icon file to draw, when the package has one.
    pub icon: Option<PathBuf>,
    pub state: ActionState,
}

/// What the Extension Manager shows about the permissions of one extension.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PermissionReport {
    pub name: String,
    /// API permissions it was installed with.
    pub required: Vec<String>,
    /// Host patterns it was installed with.
    pub required_origins: Vec<String>,
    /// API permissions it may ask for.
    pub optional: Vec<String>,
    /// Host patterns it may ask for.
    pub optional_origins: Vec<String>,
    /// Optional API permissions the user approved.
    pub granted: Vec<String>,
    /// Optional host patterns the user approved.
    pub granted_origins: Vec<String>,
}

impl PermissionReport {
    /// True when the manifest lets the extension ask for nothing more.
    pub fn has_optional(&self) -> bool {
        !self.optional.is_empty() || !self.optional_origins.is_empty()
    }
}

/// One `permissions.request` that waits for the user's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionPrompt {
    pub extension_id: String,
    /// The name the question shows.
    pub name: String,
    /// What the extension asked for and does not hold yet.
    pub request: permissions::Request,
    /// The background worker generation that asked, or 0 for a page prompt.
    pub generation: u64,
    /// Where the answer goes.
    pub target: PromptTarget,
}

/// Where the answer of a permission question belongs.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptTarget {
    /// A background context waits for the answer to a queued call.
    Background { request_id: String },
    /// A content script waits in a page.
    Page { tab_id: u64, call: bridge::BridgeCall },
}

/// The identity of one question, so it can be answered only once.
fn prompt_key(prompt: &PermissionPrompt) -> String {
    match &prompt.target {
        PromptTarget::Background { request_id } => format!(
            "background:{}:{}:{request_id}",
            prompt.extension_id, prompt.generation
        ),
        PromptTarget::Page { tab_id, call } => {
            format!("page:{}:{tab_id}:{}", prompt.extension_id, call.request_id)
        }
    }
}

/// The result of a `permissions.request`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestOutcome {
    /// The extension holds everything it asked for already: the call answers
    /// true and nothing is asked of the user.
    Granted,
    /// The user has to decide. The question waits in the prompt list.
    Ask,
}

impl Extensions {
    pub fn new(registry: Registry, profile: Rc<Profile>) -> Self {
        // G7.2: the saved dynamic scripts and network rules come back with the
        // profile, before the first page loads.
        let registered = load_registered(&profile);
        let mut network = NetworkRules::default();
        load_dynamic_rules(&profile, &mut network);
        Self {
            registry: RefCell::new(registry),
            profile,
            errors: RefCell::new(HashMap::new()),
            injected: RefCell::new(HashMap::new()),
            caps: RefCell::new(HashMap::new()),
            actions: RefCell::new(HashMap::new()),
            session: RefCell::new(HashMap::new()),
            declared: RefCell::new(HashSet::new()),
            persist: Cell::new(true),
            backgrounds: RefCell::new(RuntimeManager::new()),
            changes: RefCell::new(Vec::new()),
            prompts: RefCell::new(Vec::new()),
            settled: RefCell::new(Vec::new()),
            events: RefCell::new(Vec::new()),
            menus: RefCell::new(Vec::new()),
            alarms: RefCell::new(HashMap::new()),
            registered: RefCell::new(registered),
            network: RefCell::new(network),
            menu_counter: Cell::new(0),
        }
    }

    /// Turns saving on or off. With saving off, an install, a removal or a
    /// switch lasts until Foxium closes: `save` writes nothing, so the list on
    /// disk is the one from the last session.
    pub fn set_persist(&self, persist: bool) {
        self.persist.set(persist);
        self.profile.set_persist(persist);
    }

    pub fn persists(&self) -> bool {
        self.persist.get()
    }

    pub fn registry(&self) -> std::cell::Ref<'_, Registry> {
        self.registry.borrow()
    }

    pub fn registry_mut(&self) -> std::cell::RefMut<'_, Registry> {
        self.registry.borrow_mut()
    }

    pub fn save(&self) -> Result<(), String> {
        if !self.persist.get() {
            return Ok(());
        }
        self.registry
            .borrow()
            .save(&self.profile)
            .map_err(|error| format!("could not save the extension list: {error}"))
    }

    pub fn all(&self) -> Vec<InstalledExtension> {
        self.registry.borrow().all().to_vec()
    }

    pub fn get(&self, id: &str) -> Option<InstalledExtension> {
        self.registry.borrow().get(id).cloned()
    }

    pub fn enabled_count(&self) -> usize {
        self.registry.borrow().enabled().len()
    }

    /// Turns one extension on or off and saves the list. Turning it off also
    /// drops what it injected into pages from the bookkeeping, so the next
    /// document of any tab starts without it. A page that already runs the
    /// script keeps it until the page reloads; the manager says so.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        self.registry.borrow_mut().set_enabled(id, enabled)?;
        self.save()?;
        if enabled {
            // G6.4: a context that is enabled again gets a clean global.
            let _ = self.start_background(id);
        } else {
            for tab in self.injected.borrow_mut().values_mut() {
                tab.remove(id);
            }
            self.caps.borrow_mut().retain(|_, cap| cap.extension_id != id);
            // A disabled extension keeps no context and no listener.
            self.stop_background(id);
            self.prompts.borrow_mut().retain(|prompt| prompt.extension_id != id);
            self.events.borrow_mut().retain(|(owner, _, _)| owner != id);
            self.changes.borrow_mut().retain(|(owner, _, _)| owner != id);
            // G7.2: and no menu item, alarm or network rule. Its dynamic
            // scripts stay registered and come back when it is enabled again.
            self.menus.borrow_mut().retain(|item| item.extension_id != id);
            self.alarms.borrow_mut().remove(id);
            self.network.borrow_mut().remove_owner(id);
        }
        Ok(())
    }

    // ---------------------------------------------------------- lifecycle

    /// Copies an extension directory into the profile (Developer Mode).
    pub fn install_folder(&self, source: &Path, developer_mode: bool) -> Result<String, String> {
        let entry = install::install_from_directory(
            &mut self.registry.borrow_mut(),
            &self.profile,
            source,
            developer_mode,
        )?;
        self.save()?;
        Ok(format!("Installed {} {}", entry.name, entry.version))
    }

    /// Installs an extension from a ZIP archive (Developer Mode).
    pub fn install_zip(&self, archive: &Path, developer_mode: bool) -> Result<String, String> {
        let entry = install::install_from_zip(
            &mut self.registry.borrow_mut(),
            &self.profile,
            archive,
            developer_mode,
        )?;
        self.save()?;
        Ok(format!("Installed {} {}", entry.name, entry.version))
    }

    /// Loads an unpacked development extension in place: the registry points at
    /// the user's own folder, so an edit and a reload are enough. Nothing is
    /// copied and nothing of the folder is ever deleted.
    pub fn load_unpacked(&self, source: &Path) -> Result<String, String> {
        if !source.is_dir() {
            return Err("the unpacked folder does not exist".into());
        }
        let source = source
            .canonicalize()
            .map_err(|error| format!("cannot read that folder: {error}"))?;
        let manifest = manifest::read_from(&source).map_err(|error| error.to_string())?;
        let (compatible, warnings) = manifest::compatible(&manifest);
        let entry = InstalledExtension {
            id: registry::new_id(),
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone().unwrap_or_default(),
            source: registry::InstallSource::Directory,
            directory: source.to_string_lossy().into_owned(),
            enabled: true,
            permissions: manifest.permissions.clone(),
            host_permissions: manifest.host_permissions.clone(),
            granted_permissions: Vec::new(),
            granted_host_permissions: Vec::new(),
            manifest_version: manifest.manifest_version,
            compatible,
            warnings,
            installed_at: crate::store::now(),
            developer_mode: true,
            store: None,
            upstream_id: manifest.browser_specific_settings.as_ref().and_then(|gecko| gecko.id.clone()),
            store_key: None,
            icon: None,
            update: None,
        };
        let name = format!("{} {}", entry.name, entry.version);
        self.registry.borrow_mut().insert(entry)?;
        self.save()?;
        Ok(format!("Loaded unpacked {name}"))
    }

    /// Reads the manifest of an installed extension again, so a changed
    /// version, description or permission set shows up without a restart.
    pub fn reload(&self, id: &str) -> Result<String, String> {
        let directory = {
            let registry = self.registry.borrow();
            let entry = registry.get(id).ok_or("no such extension")?;
            PathBuf::from(&entry.directory)
        };
        let manifest = manifest::read_from(&directory).map_err(|error| error.to_string())?;
        let (compatible, warnings) = manifest::compatible(&manifest);
        {
            let mut registry = self.registry.borrow_mut();
            let entry = registry.get_mut(id).ok_or("no such extension")?;
            entry.name = manifest.name.clone();
            entry.version = manifest.version.clone();
            entry.description = manifest.description.clone().unwrap_or_default();
            entry.permissions = manifest.permissions.clone();
            entry.host_permissions = manifest.host_permissions.clone();
            entry.manifest_version = manifest.manifest_version;
            entry.compatible = compatible;
            entry.warnings = warnings;
        }
        self.save()?;
        self.injected.borrow_mut().clear();
        // A reload is a new context: the old listeners go first and the
        // completed-version marker goes, so install and activate run again.
        self.stop_background(id);
        let _ = std::fs::remove_file(worker_marker_path(&self.profile, id));
        Ok(format!("Reloaded {} {}", manifest.name, manifest.version))
    }

    /// Removes an extension: the registry entry, its copied files and its
    /// storage. An unpacked extension's own folder stays where the user keeps
    /// it (only copies inside the profile are deleted).
    pub fn remove(&self, id: &str) -> Result<String, String> {
        // The context dies before its files and its storage do.
        self.stop_background(id);
        let _ = std::fs::remove_file(worker_marker_path(&self.profile, id));
        self.prompts.borrow_mut().retain(|prompt| prompt.extension_id != id);
        self.events.borrow_mut().retain(|(owner, _, _)| owner != id);
        self.changes.borrow_mut().retain(|(owner, _, _)| owner != id);
        install::remove(&mut self.registry.borrow_mut(), &self.profile, id)?;
        self.save()?;
        self.forget_all();
        self.errors.borrow_mut().remove(id);
        self.session.borrow_mut().remove(id);
        // G7.2: nothing of a removed extension stays behind.
        self.menus.borrow_mut().retain(|item| item.extension_id != id);
        self.alarms.borrow_mut().remove(id);
        self.registered.borrow_mut().remove(id);
        self.network.borrow_mut().remove_owner(id);
        let _ = std::fs::remove_file(registered_path(&self.profile, id));
        let _ = std::fs::remove_file(network_path(&self.profile, id));
        Ok("Extension removed".into())
    }

    // ----------------------------------------------------------- documents

    /// A tab started a new document: its injected set is stale.
    pub fn forget_tab(&self, tab_id: u64) {
        self.injected
            .borrow_mut()
            .retain(|(tab, _), _| *tab != tab_id);
        self.caps.borrow_mut().retain(|_, cap| cap.tab_id != tab_id);
    }

    pub fn forget_all(&self) {
        self.injected.borrow_mut().clear();
        self.caps.borrow_mut().clear();
    }

    /// True when this extension already ran at this stage of this document.
    ///
    /// The stage is part of the question: a manifest may have a script for
    /// `document_start` and another for `document_end`, and both run once.
    pub fn was_injected(&self, tab_id: u64, extension_id: &str, at: RunAt) -> bool {
        self.was_injected_in_frame(tab_id, 0, extension_id, at)
    }

    /// G8 M13: whether `extension_id` already ran at this stage in one frame.
    pub fn was_injected_in_frame(
        &self,
        tab_id: u64,
        frame_id: u64,
        extension_id: &str,
        at: RunAt,
    ) -> bool {
        self.injected
            .borrow()
            .get(&(tab_id, frame_id))
            .and_then(|tokens| tokens.get(extension_id))
            .is_some_and(|(stages, _)| stages.contains(&at))
    }

    fn mark_injected(
        &self,
        tab_id: u64,
        frame_id: u64,
        extension_id: &str,
        at: RunAt,
        token: &str,
        origin: &str,
    ) {
        self.injected
            .borrow_mut()
            .entry((tab_id, frame_id))
            .or_default()
            .entry(extension_id.to_string())
            .and_modify(|(stages, last)| {
                stages.push(at);
                *last = token.to_string();
            })
            .or_insert_with(|| (vec![at], token.to_string()));
        self.caps.borrow_mut().insert(
            token.to_string(),
            Capability {
                extension_id: extension_id.to_string(),
                tab_id,
                origin: origin.to_string(),
            },
        );
    }

    /// Checks the capability token of a bridge call.
    ///
    /// A call is accepted only when the token was minted for this extension in
    /// this tab for the origin of the page that is loaded now. A page cannot
    /// borrow another tab's token, and a token dies when its tab navigates, so a
    /// later document on the same tab cannot replay an old call.
    pub fn check_token(
        &self,
        token: &str,
        extension_id: &str,
        tab_id: u64,
        url: &str,
    ) -> Result<(), String> {
        if token.len() != 32
            || !token
                .chars()
                .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
        {
            return Err("Foxium: the call carries no valid capability token".into());
        }
        let caps = self.caps.borrow();
        let Some(capability) = caps.get(token) else {
            return Err("Foxium: this call does not belong to a script in this page".into());
        };
        if capability.extension_id != extension_id || capability.tab_id != tab_id {
            return Err("Foxium: this call does not belong to a script in this page".into());
        }
        match origin_of(url) {
            Some(origin) if origin == capability.origin => Ok(()),
            _ => Err("Foxium: the page changed since the script started".into()),
        }
    }

    /// G7: the capability of one extension document — its popup or its options
    /// page. The document is a surface of its own, outside the tab range, so a
    /// call from it can never pass for a call from a page.
    pub fn document_capability(
        &self,
        extension_id: &str,
        surface_id: u64,
        url: &str,
    ) -> Result<(crate::extensions::bridge::ContentScriptSpec, String), String> {
        let entry = self
            .get(extension_id)
            .ok_or_else(|| "Foxium: unknown extension".to_string())?;
        if !entry.enabled {
            return Err("Foxium: this extension is disabled".to_string());
        }
        let origin = origin_of(url).ok_or_else(|| "Foxium: the document has no origin".to_string())?;
        let (mut spec, _manifest) = self
            .spec_for(&entry)
            .ok_or_else(|| "Foxium: its manifest cannot be read".to_string())?;
        let token = registry::new_id();
        spec.token = token.clone();
        spec.assets = foxium_engine::assets::extension_url(&token, is_firefox_package(&entry));
        self.caps.borrow_mut().insert(
            token.clone(),
            Capability {
                extension_id: extension_id.to_string(),
                tab_id: surface_id,
                origin,
            },
        );
        Ok((spec, token))
    }

    /// Whether the installed manifest declares an `action`.
    pub fn has_action(&self, extension_id: &str) -> bool {
        self.declared.borrow().contains(extension_id)
    }

    pub fn action_state(&self, extension_id: &str) -> ActionState {
        self.actions
            .borrow()
            .get(extension_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_badge(&self, extension_id: &str, text: &str) {
        let mut actions = self.actions.borrow_mut();
        let state = actions.entry(extension_id.to_string()).or_default();
        state.badge = text.chars().take(16).collect();
    }

    pub fn set_badge_color(&self, extension_id: &str, color: &str) {
        let mut actions = self.actions.borrow_mut();
        let state = actions.entry(extension_id.to_string()).or_default();
        state.badge_color = color.chars().take(32).collect();
    }

    pub fn set_action_title(&self, extension_id: &str, title: &str) {
        let mut actions = self.actions.borrow_mut();
        let state = actions.entry(extension_id.to_string()).or_default();
        state.title = title.chars().take(128).collect();
    }

    /// `action.setIcon`: the path is kept relative to the extension folder and
    /// checked against it, so a call cannot name a file outside the package.
    pub fn set_action_icon(&self, extension_id: &str, path: Option<String>) {
        let mut actions = self.actions.borrow_mut();
        let state = actions.entry(extension_id.to_string()).or_default();
        state.icon = path;
    }

    /// Turns a button on or off for one tab, or for every tab when `tab` is
    /// `None`, as `action.enable` and `action.disable` do.
    pub fn set_action_enabled(&self, extension_id: &str, tab: Option<u64>, enabled: bool) {
        let mut actions = self.actions.borrow_mut();
        let state = actions.entry(extension_id.to_string()).or_default();
        match tab {
            None => state.disabled_all = !enabled,
            Some(tab) => {
                if enabled {
                    state.disabled_tabs.remove(&tab);
                } else {
                    state.disabled_tabs.insert(tab);
                }
            }
        }
    }

    /// True when the button of `extension_id` is clickable in `tab`.
    pub fn action_enabled(&self, extension_id: &str, tab: u64) -> bool {
        let actions = self.actions.borrow();
        let state = actions.get(extension_id).cloned().unwrap_or_default();
        !state.disabled_all && !state.disabled_tabs.contains(&tab)
    }

    /// `pageAction.show` and `pageAction.hide`, per tab.
    pub fn show_page_action(&self, extension_id: &str, tab: u64, shown: bool) {
        let mut actions = self.actions.borrow_mut();
        let state = actions.entry(extension_id.to_string()).or_default();
        if shown {
            state.page_action_tabs.insert(tab);
        } else {
            state.page_action_tabs.remove(&tab);
        }
    }

    /// Whether a page action is shown in `tab`. A page action is hidden until
    /// the extension shows it, as in Chrome.
    pub fn page_action_shown(&self, extension_id: &str, tab: u64) -> bool {
        self.actions
            .borrow()
            .get(extension_id)
            .is_some_and(|state| state.page_action_tabs.contains(&tab))
    }

    /// The manifest a stored extension has now, for its button.
    pub fn action_button(&self, extension_id: &str) -> Option<ActionButton> {
        let entry = self.get(extension_id)?;
        if !entry.enabled {
            return None;
        }
        let directory = PathBuf::from(&entry.directory);
        let manifest = manifest::read_from(&directory).ok()?;
        let action = manifest.action.as_ref()?;
        let mut state = self.action_state(extension_id);
        state.popup = action.default_popup.clone();
        state.page_action = manifest.page_action;
        if state.title.is_empty() {
            state.title = action.default_title.clone().unwrap_or_default();
        }
        let icon = state
            .icon
            .as_deref()
            .and_then(|path| usable_icon(&directory, path))
            .or_else(|| {
                // The largest declared size is the sharpest on a HiDPI screen.
                let mut sizes: Vec<(&String, &String)> = action.default_icon.iter().collect();
                if sizes.is_empty() {
                    sizes = manifest.icons.iter().collect();
                }
                sizes.sort_by_key(|(size, _)| size.parse::<u32>().unwrap_or(0));
                sizes
                    .iter()
                    .rev()
                    .find_map(|(_, path)| usable_icon(&directory, path))
            });
        Some(ActionButton {
            extension_id: extension_id.to_string(),
            name: entry.name.clone(),
            icon,
            state,
        })
    }

    /// Every toolbar button of an enabled extension with an action, in the
    /// order the manager lists them.
    pub fn action_buttons(&self) -> Vec<ActionButton> {
        let ids: Vec<String> = self
            .registry
            .borrow()
            .enabled()
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        ids.iter()
            .filter_map(|id| self.action_button(id))
            .collect()
    }

    // ------------------------------------------------- G7.2 context menus

    /// Creates one menu item. The id is the one the extension chose, or a name
    /// this browser generates. A parent must exist, as in Chrome.
    pub fn menu_create(&self, extension_id: &str, value: &Value) -> Result<String, String> {
        let id = match value.get("id") {
            None | Some(Value::Null) => {
                let number = self.menu_counter.get() + 1;
                self.menu_counter.set(number);
                format!("foxium-menu-{number}")
            }
            Some(Value::String(id)) if !id.is_empty() && id.len() <= 64 => id.clone(),
            Some(Value::Number(number)) => number.to_string(),
            Some(_) => return Err("Foxium: a menu item id must be 1 to 64 characters".into()),
        };
        let mut menus = self.menus.borrow_mut();
        if menus
            .iter()
            .any(|item| item.extension_id == extension_id && item.id == id)
        {
            return Err(format!("Foxium: the menu item {id} already exists"));
        }
        let item = MenuItem::from_json(extension_id, value, id.clone())?;
        if let Some(parent) = &item.parent
            && !menus
                .iter()
                .any(|other| other.extension_id == extension_id && &other.id == parent)
        {
            return Err(format!("Foxium: there is no menu item {parent}"));
        }
        if menus.iter().filter(|item| item.extension_id == extension_id).count()
            >= integration::MAX_MENU_ITEMS
        {
            return Err(format!(
                "Foxium: an extension may create at most {} menu items",
                integration::MAX_MENU_ITEMS
            ));
        }
        menus.push(item);
        Ok(id)
    }

    pub fn menu_update(&self, extension_id: &str, id: &str, changes: &Value) -> Result<(), String> {
        let mut menus = self.menus.borrow_mut();
        let item = menus
            .iter_mut()
            .find(|item| item.extension_id == extension_id && item.id == id)
            .ok_or_else(|| format!("Foxium: there is no menu item {id}"))?;
        item.update(changes)
    }

    /// Removes one item and its children.
    pub fn menu_remove(&self, extension_id: &str, id: &str) -> Result<(), String> {
        let mut menus = self.menus.borrow_mut();
        let exists = menus
            .iter()
            .any(|item| item.extension_id == extension_id && item.id == id);
        if !exists {
            return Err(format!("Foxium: there is no menu item {id}"));
        }
        let mut gone = vec![id.to_string()];
        let mut index = 0;
        while index < gone.len() {
            let parent = gone[index].clone();
            for item in menus.iter() {
                if item.extension_id == extension_id
                    && item.parent.as_deref() == Some(parent.as_str())
                {
                    gone.push(item.id.clone());
                }
            }
            index += 1;
        }
        menus.retain(|item| !(item.extension_id == extension_id && gone.contains(&item.id)));
        Ok(())
    }

    pub fn menu_remove_all(&self, extension_id: &str) {
        self.menus
            .borrow_mut()
            .retain(|item| item.extension_id != extension_id);
    }

    /// The menu items of the enabled extensions, in creation order.
    pub fn menu_items(&self) -> Vec<MenuItem> {
        let enabled: HashSet<String> = self
            .registry
            .borrow()
            .enabled()
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        self.menus
            .borrow()
            .iter()
            .filter(|item| enabled.contains(&item.extension_id))
            .cloned()
            .collect()
    }

    /// Every stored item of one extension, whatever the registry says. The
    /// menu itself shows only the items of enabled extensions.
    pub fn menu_items_of(&self, extension_id: &str) -> Vec<MenuItem> {
        self.menus
            .borrow()
            .iter()
            .filter(|item| item.extension_id == extension_id)
            .cloned()
            .collect()
    }

    /// The menu item that a click at `target` would run, per extension.
    pub fn menu_item(&self, extension_id: &str, id: &str) -> Option<MenuItem> {
        self.menus
            .borrow()
            .iter()
            .find(|item| item.extension_id == extension_id && item.id == id)
            .cloned()
    }

    // -------------------------------------------------------------- alarms

    pub fn alarm_create(&self, extension_id: &str, name: &str, info: &Value) -> Result<(), String> {
        let now = crate::store::now_ms();
        let alarm = Alarm::new(name, info, now)?;
        let mut alarms = self.alarms.borrow_mut();
        let list = alarms.entry(extension_id.to_string()).or_default();
        if list.iter().all(|known| known.name != name)
            && list.len() >= integration::MAX_ALARMS
        {
            return Err(format!(
                "Foxium: an extension may hold at most {} alarms",
                integration::MAX_ALARMS
            ));
        }
        list.retain(|known| known.name != name);
        list.push(alarm);
        Ok(())
    }

    pub fn alarm_clear(&self, extension_id: &str, name: &str) -> bool {
        let mut alarms = self.alarms.borrow_mut();
        let Some(list) = alarms.get_mut(extension_id) else {
            return false;
        };
        let before = list.len();
        list.retain(|alarm| alarm.name != name);
        before != list.len()
    }

    pub fn alarm_clear_all(&self, extension_id: &str) -> bool {
        self.alarms
            .borrow_mut()
            .remove(extension_id)
            .is_some()
    }

    pub fn alarm_get(&self, extension_id: &str, name: &str) -> Option<Alarm> {
        self.alarms
            .borrow()
            .get(extension_id)
            .and_then(|list| list.iter().find(|alarm| alarm.name == name).cloned())
    }

    pub fn alarm_list(&self, extension_id: &str) -> Vec<Alarm> {
        self.alarms
            .borrow()
            .get(extension_id)
            .cloned()
            .unwrap_or_default()
    }

    /// The alarms that are due now, oldest first. A repeating alarm moves to
    /// its next time; a one-shot alarm is removed. The event is sent by the
    /// caller, so this method only changes the stored times.
    pub fn take_due_alarms(&self, now_ms: i64) -> Vec<(String, Alarm)> {
        let mut out = Vec::new();
        let mut alarms = self.alarms.borrow_mut();
        for (extension_id, list) in alarms.iter_mut() {
            let mut keep = Vec::new();
            for alarm in list.drain(..) {
                if alarm.scheduled_time > now_ms {
                    keep.push(alarm);
                    continue;
                }
                out.push((extension_id.clone(), alarm.clone()));
                if let Some(next) = alarm.next_time(now_ms) {
                    let mut moved = alarm;
                    moved.scheduled_time = next;
                    keep.push(moved);
                }
            }
            *list = keep;
        }
        out.sort_by_key(|(_, alarm)| alarm.scheduled_time);
        out
    }

    /// The earliest stored alarm time, so one timer can wait for it.
    pub fn next_alarm_time(&self) -> Option<i64> {
        self.alarms
            .borrow()
            .values()
            .flat_map(|list| list.iter().map(|alarm| alarm.scheduled_time))
            .min()
    }

    // ---------------------------------------------------- dynamic scripts

    /// `scripting.registerContentScripts`: adds the scripts, refuses a duplicate
    /// id, and writes the persistent ones to the profile.
    pub fn register_scripts(&self, extension_id: &str, list: &Value) -> Result<(), String> {
        let Value::Array(items) = list else {
            return Err("Foxium: registerContentScripts needs an array of scripts".into());
        };
        let mut registered = self.registered.borrow_mut();
        let scripts = registered.entry(extension_id.to_string()).or_default();
        let mut next = scripts.clone();
        for item in items {
            let script = RegisteredScript::from_json(item)?;
            if next.iter().any(|known| known.id == script.id) {
                return Err(format!(
                    "Foxium: the dynamic script {} is already registered",
                    script.id
                ));
            }
            next.push(script);
            if next.len() > integration::MAX_REGISTERED_SCRIPTS {
                return Err(format!(
                    "Foxium: an extension may register at most {} dynamic scripts",
                    integration::MAX_REGISTERED_SCRIPTS
                ));
            }
        }
        *scripts = next;
        drop(registered);
        save_registered(&self.profile, extension_id, &self.registered_scripts(extension_id))?;
        Ok(())
    }

    /// `scripting.unregisterContentScripts`: `filter` may name ids; an empty
    /// filter removes every dynamic script of the extension.
    pub fn unregister_scripts(&self, extension_id: &str, filter: &Value) -> Result<(), String> {
        let ids: Vec<String> = match filter.get("ids") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| "Foxium: a script id must be text".to_string())
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("Foxium: filter.ids must be an array".into()),
        };
        {
            let mut registered = self.registered.borrow_mut();
            let Some(scripts) = registered.get_mut(extension_id) else {
                return Ok(());
            };
            if ids.is_empty() {
                scripts.clear();
            } else {
                let before = scripts.len();
                scripts.retain(|script| !ids.contains(&script.id));
                if before == scripts.len() {
                    return Err("Foxium: no dynamic script matches the filter".into());
                }
            }
        }
        save_registered(&self.profile, extension_id, &self.registered_scripts(extension_id))?;
        Ok(())
    }

    /// `scripting.updateContentScripts`: replaces the fields of the named
    /// scripts. The id and the persistence flag are kept.
    pub fn update_scripts(&self, extension_id: &str, list: &Value) -> Result<(), String> {
        let Value::Array(items) = list else {
            return Err("Foxium: updateContentScripts needs an array of scripts".into());
        };
        {
            let mut registered = self.registered.borrow_mut();
            let scripts = registered.entry(extension_id.to_string()).or_default();
            for item in items {
                let replacement = RegisteredScript::from_json(item)?;
                let Some(existing) = scripts.iter_mut().find(|script| script.id == replacement.id)
                else {
                    return Err(format!(
                        "Foxium: the dynamic script {} is not registered",
                        replacement.id
                    ));
                };
                *existing = replacement;
            }
        }
        save_registered(&self.profile, extension_id, &self.registered_scripts(extension_id))?;
        Ok(())
    }

    pub fn registered_scripts(&self, extension_id: &str) -> Vec<RegisteredScript> {
        self.registered
            .borrow()
            .get(extension_id)
            .cloned()
            .unwrap_or_default()
    }

    // ------------------------------------------------------- network rules

    pub fn update_dynamic_rules(&self, extension_id: &str, add: &Value, remove: &Value) -> Result<(), String> {
        self.network
            .borrow_mut()
            .update_dynamic(extension_id, add, remove)?;
        let rules = self.dynamic_rules(extension_id);
        save_network_rules(&self.profile, extension_id, &rules)
    }

    pub fn update_session_rules(&self, extension_id: &str, add: &Value, remove: &Value) -> Result<(), String> {
        self.network
            .borrow_mut()
            .update_session(extension_id, add, remove)
    }

    pub fn dynamic_rules(&self, extension_id: &str) -> Vec<Value> {
        self.network.borrow().dynamic(extension_id)
    }

    pub fn session_rules(&self, extension_id: &str) -> Vec<Value> {
        self.network.borrow().session(extension_id)
    }

    /// The one ordered list the engine applies.
    pub fn compiled_network_rules(&self) -> Vec<String> {
        self.network.borrow().compile()
    }

    pub fn dropped_network_rules(&self) -> usize {
        self.network.borrow().dropped()
    }

    /// Reads the static rule sets of every enabled extension. A rule file that
    /// cannot be read is recorded as an error of that extension; the others
    /// still load.
    pub fn load_static_network_rules(&self) {
        let entries: Vec<InstalledExtension> = self.registry.borrow().all().to_vec();
        for entry in entries {
            if !entry.enabled {
                self.network.borrow_mut().remove_owner(&entry.id);
                continue;
            }
            let directory = PathBuf::from(&entry.directory);
            let (rules, problems) = network::static_rules_of(&directory, &entry.id);
            for problem in problems.iter().take(4) {
                self.record_error(&format!("ext:{}", entry.id), problem);
            }
            self.network.borrow_mut().set_static(&entry.id, rules);
        }
    }

    /// The enabled extension with the manifest of its installed directory,
    /// ready to be injected.
    fn spec_for(&self, entry: &InstalledExtension) -> Option<(ContentScriptSpec, manifest::Manifest)> {
        let directory = PathBuf::from(&entry.directory);
        let manifest = match manifest::read_from(&directory) {
            Ok(manifest) => manifest,
            Err(error) => {
                self.record_error(&entry.id, &format!("cannot read its manifest: {error}"));
                return None;
            }
        };
        if manifest.action.is_some() {
            self.declared.borrow_mut().insert(entry.id.clone());
        } else {
            self.declared.borrow_mut().remove(&entry.id);
        }
        let messages = manifest::messages(&directory, manifest.default_locale.as_deref());
        let spec = ContentScriptSpec {
            id: entry.id.clone(),
            // G6.5: a content script gets the required permissions and the
            // optional ones the user approved, never more.
            permissions: entry.effective_permissions(),
            host_permissions: entry.effective_host_permissions(),
            locale: manifest
                .default_locale
                .clone()
                .unwrap_or_else(bridge::system_locale),
            messages_json: serde_json::to_string(&messages).unwrap_or_else(|_| "{}".into()),
            // Filled in by `scripts_for`, which mints the token for this
            // document. The manifest text is what `runtime.getManifest`
            // answers with.
            token: String::new(),
            has_action: manifest.action.is_some(),
            manifest_json: serde_json::to_string(&manifest).unwrap_or_else(|_| "{}".into()),
            // `scripts_for` gives the real address, once it has a token.
            assets: String::new(),
            // A Firefox package's content scripts test the Xray view.
            firefox_xray: is_firefox_package(entry),
        };
        Some((spec, manifest))
    }

    /// The scripts that `url` needs at `at`, as ready `evaluate_javascript`
    /// bodies: `(extension id, script)`. CSS comes before JavaScript, as in a
    /// browser. Each extension that runs here also brings one [`Grant`]: the
    /// files its page may load, under the token of this injection.
    pub fn scripts_for(&self, tab_id: u64, url: &str, at: RunAt) -> Injection {
        self.scripts_for_frame(tab_id, 0, url, at, false)
    }

    /// G8 M13: the scripts `url` needs at `at` in one frame. Child frames
    /// (`frame_id != 0`) only receive content scripts with `all_frames` set.
    pub fn scripts_for_frame(
        &self,
        tab_id: u64,
        frame_id: u64,
        url: &str,
        at: RunAt,
        all_frames_only: bool,
    ) -> Injection {
        let mut scripts = Vec::new();
        let mut grants = Vec::new();
        // A capability token is only useful on a web page: its origin is part
        // of the token, and a page without an origin gets no browser API.
        let Some(origin) = origin_of(url) else {
            return Injection { scripts, grants };
        };
        let enabled: Vec<InstalledExtension> =
            self.registry.borrow().enabled().into_iter().cloned().collect();
        for entry in enabled {
            if self.was_injected_in_frame(tab_id, frame_id, &entry.id, at) {
                continue;
            }
            let Some((mut spec, manifest)) = self.spec_for(&entry) else {
                continue;
            };
            let token = registry::new_id();
            spec.token = token.clone();
            spec.assets = foxium_engine::assets::extension_url(&token, is_firefox_package(&entry));
            let mut budget = MAX_SCRIPT_BYTES;
            let mut any = false;
            for script in &manifest.content_scripts {
                if script.run_at != at
                    || !manifest::runs_on(script, url)
                    || (all_frames_only && !script.all_frames)
                {
                    continue;
                }
                any = true;
                let css = read_files(&PathBuf::from(&entry.directory), &script.css, &mut budget);
                if !css.is_empty() {
                    scripts.push(InjectedScript {
                        extension_id: entry.id.clone(),
                        world: manifest::ScriptWorld::Isolated,
                        body: bridge::css_injection(&entry.id, &css),
                    });
                }
                let js = read_files(&PathBuf::from(&entry.directory), &script.js, &mut budget);
                if !js.is_empty() {
                    let body = match script.world {
                        manifest::ScriptWorld::Main => bridge::main_injection(&js),
                        manifest::ScriptWorld::Isolated => bridge::injection(&spec, &js),
                    };
                    scripts.push(InjectedScript {
                        extension_id: entry.id.clone(),
                        world: script.world,
                        body,
                    });
                }
            }
            // G7.2: the dynamic scripts of this extension join its manifest
            // scripts for the same stage, so a document injects each one once.
            for script in self.registered_scripts(&entry.id) {
                if !script.runs_on(url, at) || (all_frames_only && !script.all_frames) {
                    continue;
                }
                any = true;
                let directory = PathBuf::from(&entry.directory);
                let css = read_files(&directory, &script.css, &mut budget);
                if !css.is_empty() {
                    scripts.push(InjectedScript {
                        extension_id: entry.id.clone(),
                        world: manifest::ScriptWorld::Isolated,
                        body: bridge::css_injection(&entry.id, &css),
                    });
                }
                let js = read_files(&directory, &script.js, &mut budget);
                if !js.is_empty() {
                    let body = match script.world {
                        manifest::ScriptWorld::Main => bridge::main_injection(&js),
                        manifest::ScriptWorld::Isolated => bridge::injection(&spec, &js),
                    };
                    scripts.push(InjectedScript {
                        extension_id: entry.id.clone(),
                        world: script.world,
                        body,
                    });
                }
            }
            if any {
                self.mark_injected(tab_id, frame_id, &entry.id, at, &token, &origin);
                grants.push(Grant {
                    tab_id,
                    token,
                    directory: entry.directory.clone(),
                    files: page_files(&manifest, &entry.id),
                });
            }
        }
        Injection { scripts, grants }
    }

    // ------------------------------------------------------- store packages

    /// Installs a CRX, XPI or ZIP file the user picked.
    pub fn install_package(&self, path: &Path, developer_mode: bool) -> Result<String, String> {
        let entry = install::install_package(
            &mut self.registry.borrow_mut(),
            &self.profile,
            path,
            developer_mode,
        )?;
        self.save()?;
        self.forget_all();
        self.note_event(
            &entry.id,
            "runtime.onInstalled",
            json!({ "reason": "install" }),
        );
        Ok(format!(
            "Installed {} {} ({})",
            entry.name,
            entry.version,
            entry.source_label()
        ))
    }

    /// Installs a package that a store just delivered, in memory. `key` is the
    /// Chrome id or the Firefox add-on slug the store URL named.
    pub fn install_download(
        &self,
        bytes: &[u8],
        store: Store,
        key: &str,
    ) -> Result<String, String> {
        let entry = match store {
            Store::ChromeWebStore => install::install_crx_bytes(
                &mut self.registry.borrow_mut(),
                &self.profile,
                bytes,
                Some(store),
            ),
            Store::FirefoxAddons => {
                let package = update::temporary_package(bytes, "the add-on package")?;
                let result = install::install_xpi_file(
                    &mut self.registry.borrow_mut(),
                    &self.profile,
                    &package,
                    false,
                    Some(store),
                );
                let _ = std::fs::remove_file(&package);
                result
            }
        }?;
        if entry.store_key.as_deref() != Some(key) {
            if let Some(stored) = self.registry.borrow_mut().get_mut(&entry.id) {
                stored.store_key = Some(key.to_string());
            }
        }
        self.save()?;
        self.forget_all();
        self.note_event(
            &entry.id,
            "runtime.onInstalled",
            json!({ "reason": "install" }),
        );
        Ok(format!(
            "Installed {} {} from the {}",
            entry.name,
            entry.version,
            store.label()
        ))
    }

    /// Records the add-on name (Firefox) or id (Chrome) a store URL named, so a
    /// later update check can find the same package.
    pub fn set_store_key(&self, id: &str, key: &str) {
        if let Some(entry) = self.registry.borrow_mut().get_mut(id) {
            entry.store_key = Some(key.to_string());
        }
        let _ = self.save();
    }

    /// What an update check needs for every extension that came from a store.
    pub fn update_requests(&self) -> Vec<(String, update::Request)> {
        self.registry
            .borrow()
            .all()
            .iter()
            .filter_map(|entry| {
                let store = entry.store?;
                let key = entry.store_key.clone()?;
                Some((
                    entry.id.clone(),
                    update::Request {
                        store,
                        key,
                        version: entry.version.clone(),
                    },
                ))
            })
            .collect()
    }

    /// Stores the result of a check: the release, or a retraction of an earlier
    /// one when the check says there is nothing newer.
    pub fn record_release(&self, id: &str, release: Option<update::Release>) {
        {
            let mut registry = self.registry.borrow_mut();
            let Some(entry) = registry.get_mut(id) else {
                return;
            };
            entry.update = release.map(|release| registry::UpdateInfo {
                version: release.version,
                download_url: release.url,
                permissions_added: Vec::new(),
                checked_at: crate::store::now(),
            });
        }
        let _ = self.save();
    }

    /// Installs a downloaded update for `id`.
    ///
    /// `consent` must be true when the new package asks for a permission the
    /// installed one does not have; without it the call stops and names them, so
    /// the manager can ask. The package is verified again inside
    /// [`install::upgrade`], so a bad download cannot replace anything.
    pub fn apply_update(&self, id: &str, bytes: &[u8], consent: bool) -> Result<String, String> {
        let (store, current_permissions, current_version, upstream) = {
            let registry = self.registry.borrow();
            let entry = registry
                .get(id)
                .ok_or_else(|| format!("no extension with the id {id} is installed"))?;
            (
                entry.store,
                entry.permissions.clone(),
                entry.version.clone(),
                entry.upstream_id.clone(),
            )
        };
        let store = store.ok_or("this extension did not come from a store")?;
        let package = update::temporary_package(bytes, "the update")?;
        let result = (|| {
            let inspection = install::inspect(&package)?;
            if !version::is_newer(&inspection.version, &current_version) {
                return Err(format!(
                    "the downloaded package is {} and {current_version} is installed",
                    inspection.version
                ));
            }
            let added: Vec<String> = inspection
                .permissions
                .iter()
                .filter(|permission| !current_permissions.contains(permission))
                .cloned()
                .collect();
            if !added.is_empty() && !consent {
                return Err(format!(
                    "NEEDS CONSENT: the update asks for {}",
                    added.join(", ")
                ));
            }
            let entry = install::upgrade(
                &mut self.registry.borrow_mut(),
                &self.profile,
                id,
                &package,
            )?;
            let _ = store;
            let _ = &upstream;
            self.save()?;
            self.stop_background(id);
            self.forget_all();
            Ok(format!("Updated {} to {}", entry.name, entry.version))
        })();
        let _ = std::fs::remove_file(&package);
        result
    }

    // ------------------------------------------------------------- storage

    fn storage_path(&self, extension_id: &str) -> PathBuf {
        registry::storage_dir(&self.profile).join(format!("{extension_id}.json"))
    }

    /// The whole stored object of one extension. An empty object when nothing
    /// was stored or the file is damaged.
    pub fn storage_read(&self, extension_id: &str) -> Map<String, Value> {
        let path = self.storage_path(extension_id);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| match value {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn storage_write(&self, extension_id: &str, map: &Map<String, Value>) -> Result<(), String> {
        let path = self.storage_path(extension_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create the storage directory: {error}"))?;
        }
        let text = serde_json::to_string(&Value::Object(map.clone()))
            .map_err(|error| format!("cannot encode the storage: {error}"))?;
        std::fs::write(&path, text).map_err(|error| format!("cannot write the storage: {error}"))
    }

    /// `chrome.storage.local.get`: `keys` is `null`, a string, an array of
    /// strings or an object of defaults, exactly as Chromium defines it.
    pub fn storage_get(&self, extension_id: &str, keys: &Value) -> Value {
        pick(&self.storage_read(extension_id), keys)
    }

    /// `chrome.storage.session`, the area that lives in memory only. It is
    /// kept for the life of the browser process and is never written to the
    /// profile, which is what Chrome's session area does too.
    pub fn session_get(&self, extension_id: &str, keys: &Value) -> Value {
        pick(&self.session_read(extension_id), keys)
    }

    pub fn session_read(&self, extension_id: &str) -> Map<String, Value> {
        self.session
            .borrow()
            .get(extension_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn session_set(&self, extension_id: &str, items: &Value) -> Result<(), String> {
        let Value::Object(items) = items else {
            return Err("storage.session.set needs an object of items".into());
        };
        let mut session = self.session.borrow_mut();
        let stored = session.entry(extension_id.to_string()).or_default();
        for (key, value) in items {
            stored.insert(key.clone(), value.clone());
        }
        Ok(())
    }

    pub fn session_remove(&self, extension_id: &str, keys: &Value) -> Result<(), String> {
        let mut session = self.session.borrow_mut();
        let stored = session.entry(extension_id.to_string()).or_default();
        for key in string_list(keys) {
            stored.remove(&key);
        }
        Ok(())
    }

    pub fn session_clear(&self, extension_id: &str) {
        self.session.borrow_mut().remove(extension_id);
    }

    /// The messages of an extension's `_locales` files, for `chrome.i18n`.
    /// The prelude carries them, so `i18n.getMessage` stays synchronous, as
    /// it is in Chrome and Firefox.
    pub fn messages(&self, extension_id: &str) -> std::collections::BTreeMap<String, String> {
        let Some(entry) = self.get(extension_id) else {
            return std::collections::BTreeMap::new();
        };
        let directory = PathBuf::from(&entry.directory);
        let locale = manifest::read_from(&directory)
            .ok()
            .and_then(|manifest| manifest.default_locale);
        manifest::messages(&directory, locale.as_deref())
    }

    /// `chrome.storage.local.set`: the local area.
    pub fn storage_set(&self, extension_id: &str, items: &Value) -> Result<(), String> {
        self.storage_set_in(extension_id, "local", items)
    }

    /// `chrome.storage.sync.set` and `chrome.storage.local.set`.
    ///
    /// G6.5: the two areas share one store in this build, but a change reports
    /// the area it was written in, because a listener is told the area name and
    /// extensions compare it (`namespace === "sync"`). See
    /// `docs/G6_5_PERMISSIONS.md`.
    pub fn storage_set_in(
        &self,
        extension_id: &str,
        area: &str,
        items: &Value,
    ) -> Result<(), String> {
        let Value::Object(items) = items else {
            return Err("storage.set needs an object of items".into());
        };
        let mut map = self.storage_read(extension_id);
        let mut changes = Map::new();
        for (key, value) in items {
            let old = map.get(key).cloned();
            if old.as_ref() == Some(value) {
                continue;
            }
            map.insert(key.clone(), value.clone());
            changes.insert(
                key.clone(),
                change_record(old, Some(value.clone())),
            );
        }
        let written = self.storage_write(extension_id, &map);
        if written.is_ok() && !changes.is_empty() {
            self.note_change(extension_id, area, Value::Object(changes));
        }
        written
    }

    pub fn storage_remove(&self, extension_id: &str, keys: &Value) -> Result<(), String> {
        self.storage_remove_in(extension_id, "local", keys)
    }

    pub fn storage_remove_in(
        &self,
        extension_id: &str,
        area: &str,
        keys: &Value,
    ) -> Result<(), String> {
        let mut map = self.storage_read(extension_id);
        let mut changes = Map::new();
        for key in string_list(keys) {
            if let Some(old) = map.remove(&key) {
                changes.insert(key, change_record(Some(old), None));
            }
        }
        let written = self.storage_write(extension_id, &map);
        if written.is_ok() && !changes.is_empty() {
            self.note_change(extension_id, area, Value::Object(changes));
        }
        written
    }

    pub fn storage_clear(&self, extension_id: &str) -> Result<(), String> {
        self.storage_clear_in(extension_id, "local")
    }

    pub fn storage_clear_in(&self, extension_id: &str, area: &str) -> Result<(), String> {
        let map = self.storage_read(extension_id);
        let written = self.storage_write(extension_id, &Map::new());
        if written.is_ok() && !map.is_empty() {
            let changes: Map<String, Value> = map
                .into_iter()
                .map(|(key, old)| (key, change_record(Some(old), None)))
                .collect();
            self.note_change(extension_id, area, Value::Object(changes));
        }
        written
    }

    /// Keeps one storage change set, and the area it was written in, for the
    /// contexts that listen to it.
    fn note_change(&self, extension_id: &str, area: &str, changes: Value) {
        let mut queue = self.changes.borrow_mut();
        // A long run of writes cannot grow this list without end.
        if queue.len() >= 64 {
            queue.remove(0);
        }
        queue.push((extension_id.to_string(), area.to_string(), changes));
    }

    /// The storage changes that no context has seen yet, oldest first:
    /// `(extension id, area, changes)`.
    pub fn take_storage_changes(&self) -> Vec<(String, String, Value)> {
        std::mem::take(&mut *self.changes.borrow_mut())
    }

    /// Keeps one browser event for the contexts of an extension.
    pub fn note_event(&self, extension_id: &str, event: &str, payload: Value) {
        let mut queue = self.events.borrow_mut();
        if queue.len() >= 64 {
            queue.remove(0);
        }
        queue.push((extension_id.to_string(), event.to_string(), payload));
    }

    /// The browser events that no context has heard yet, oldest first.
    pub fn take_events(&self) -> Vec<(String, String, Value)> {
        std::mem::take(&mut *self.events.borrow_mut())
    }

    /// Whether the content script of `extension_id` ran in the current document
    /// of `tab_id`.
    pub fn has_injection(&self, tab_id: u64, extension_id: &str) -> bool {
        self.injected
            .borrow()
            .get(&(tab_id, 0))
            .is_some_and(|scripts| scripts.contains_key(extension_id))
    }

    /// The tabs whose current document carries the content script of
    /// `extension_id`.
    pub fn injected_tabs(&self, extension_id: &str) -> Vec<u64> {
        self.injected
            .borrow()
            .iter()
            .filter(|((_, frame_id), scripts)| *frame_id == 0 && scripts.contains_key(extension_id))
            .map(|((tab_id, _), _)| *tab_id)
            .collect()
    }

    // ---------------------------------------------------- background runtime

    /// The scripts a manifest asks to run in the background, read from the
    /// installed copy of the extension.
    pub fn background_plan(
        &self,
        entry: &InstalledExtension,
    ) -> Result<Option<BackgroundPlan>, String> {
        let directory = PathBuf::from(&entry.directory);
        let manifest = manifest::read_from(&directory)
            .map_err(|error| format!("cannot read its manifest: {error}"))?;
        let Some(background) = manifest.background.clone() else {
            return Ok(None);
        };
        let (scripts, kind) = if let Some(worker) = &background.service_worker {
            let scripts = runtime::read_service_worker(&directory, worker)?;
            if scripts.is_empty() {
                return Ok(None);
            }
            (scripts, runtime::BackgroundKind::ServiceWorker)
        } else {
            if background.scripts.is_empty() && background.page.is_none() {
                return Ok(None);
            }
            let scripts = runtime::read_background(&directory, &background)?;
            if scripts.is_empty() {
                return Ok(None);
            }
            (scripts, runtime::BackgroundKind::Persistent)
        };
        Ok(Some(BackgroundPlan {
            id: entry.id.clone(),
            permissions: entry.effective_permissions(),
            manifest: serde_json::to_string(&manifest).unwrap_or_else(|_| "{}".to_string()),
            scheme: foxium_engine::assets::extension_scheme(is_firefox_package(entry)).to_string(),
            scripts,
            kind,
        }))
    }

    /// Starts the background context of one enabled extension.
    pub fn start_background(&self, id: &str) -> Result<(), String> {
        let Some(entry) = self.get(id) else {
            return Err(format!("no extension with the id {id} is installed"));
        };
        if !entry.enabled || !entry.compatible {
            return Ok(());
        }
        let plan = match self.background_plan(&entry) {
            Ok(Some(plan)) => plan,
            Ok(None) => return Ok(()),
            Err(problem) => {
                self.record_error(&format!("ext:{id}"), &problem);
                return Err(problem);
            }
        };
        let is_worker = plan.kind == runtime::BackgroundKind::ServiceWorker;
        let ready = is_worker
            && read_worker_marker(&self.profile, id)
                .is_some_and(|version| version == entry.version);
        if is_worker {
            if ready {
                self.backgrounds.borrow_mut().mark_worker_ready(id);
            } else {
                self.backgrounds.borrow_mut().forget(id);
            }
        }
        let started = self.backgrounds.borrow_mut().start(&plan);
        match started {
            Ok(()) => {
                // The marker is written only now, when install and activate
                // have actually completed. A pending waitUntil leaves it out.
                self.flush_worker_markers();
                Ok(())
            }
            Err(problem) => {
                self.record_error(&format!("ext:{id}"), &problem);
                Err(problem)
            }
        }
    }

    /// Writes the installed-version marker of service workers whose install and
    /// activate just completed. The write is atomic: a temporary file is
    /// renamed over the marker, so a crash cannot leave half a version.
    fn flush_worker_markers(&self) {
        let completed = self.backgrounds.borrow_mut().take_completed_workers();
        for id in completed {
            let Some(entry) = self.get(&id) else {
                continue;
            };
            let marker = worker_marker_path(&self.profile, &id);
            if let Some(parent) = marker.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let temporary = marker.with_extension("txt.tmp");
            let write = || -> std::io::Result<()> {
                std::fs::write(&temporary, format!("{}\n", entry.version))?;
                std::fs::rename(&temporary, &marker)
            };
            if let Err(error) = write() {
                let _ = std::fs::remove_file(&temporary);
                tracing::warn!(%error, extension = %id, "cannot record the service worker version");
            }
        }
    }

    /// Makes sure a service worker of `id` is running, starting it when it is
    /// stopped. `Ok(false)` means the extension has no service worker plan or
    /// is disabled; `Err` means a worker was needed but failed to start.
    fn ensure_service_worker(&self, id: &str) -> Result<bool, String> {
        if self.is_background_running(id) {
            return Ok(true);
        }
        let Some(entry) = self.get(id) else {
            return Ok(false);
        };
        if !entry.enabled || !entry.compatible {
            return Ok(false);
        }
        let plan = match self.background_plan(&entry) {
            Ok(Some(plan)) => plan,
            Ok(None) => return Ok(false),
            Err(problem) => {
                self.record_error(&format!("ext:{id}"), &problem);
                return Err(problem);
            }
        };
        if plan.kind != runtime::BackgroundKind::ServiceWorker {
            return Ok(false);
        }
        self.start_background(id)?;
        if self.is_background_running(id) {
            Ok(true)
        } else {
            let reason = match self.background_state(id) {
                runtime::State::Failed(problem) => problem,
                other => format!("the worker is {}", other.label()),
            };
            Err(reason)
        }
    }

    /// Wakes a stopped service worker for an event or a message. Persistent
    /// background scripts are started with the browser and are not woken here.
    pub fn wake_background(&self, id: &str) -> bool {
        match self.ensure_service_worker(id) {
            Ok(running) => running,
            Err(problem) => {
                tracing::warn!(extension = %id, %problem, "service worker did not wake");
                false
            }
        }
    }

    /// G6.5: drops the statements of earlier builds that are no longer true.
    ///
    /// An entry keeps the warnings of its installation, so an extension that
    /// was installed before G6.4 still says its background page does not run,
    /// and one from before G6.5 still says optional host permissions cannot be
    /// granted. Both are false now. Only those two sentences go; every other
    /// warning, including the facts about the package signature, stays.
    pub fn refresh_warnings(&self) -> Result<(), String> {
        const RETIRED: [&str; 6] = [
            "Background pages do not run in Foxium; the extension's content scripts still work.",
            "A Manifest V3 service worker does not run in Foxium: Servo 0.8 has no worker global. The extension's content scripts still work.",
            "Optional host permissions cannot be granted yet.",
            "Its options page is not shown by Foxium yet.",
            "The commands are read, but no keyboard shortcut is bound yet.",
            "The manifest field \"declarative_net_request\" is not supported and is ignored.",
        ];
        let mut changed = false;
        {
            let mut registry = self.registry.borrow_mut();
            for entry in registry.all_mut() {
                let before = entry.warnings.len();
                entry
                    .warnings
                    .retain(|warning| !RETIRED.contains(&warning.as_str()));
                changed |= entry.warnings.len() != before;
            }
        }
        if changed {
            self.save()?;
        }
        Ok(())
    }

    /// Starts every background context that should run now.
    ///
    /// Each start is isolated: an extension that throws is marked failed and
    /// the remaining extensions still start. See
    /// [`runtime::START_AT_BROWSER_START`].
    pub fn start_backgrounds(&self) {
        if !runtime::START_AT_BROWSER_START {
            return;
        }
        let ids: Vec<String> = self
            .registry
            .borrow()
            .enabled()
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        let mut started = Vec::new();
        for id in ids {
            match self.start_background(&id) {
                Ok(()) => {
                    if self.is_background_running(&id) {
                        started.push(id);
                    }
                }
                Err(problem) => {
                    tracing::warn!(extension = %id, %problem, "extension background did not start");
                }
            }
        }
        tracing::debug!(
            count = started.len(),
            ids = ?started,
            "extension background contexts"
        );
        // G7.2: a static rule set is read from the package, so a reload of the
        // extension reads it again.
        self.load_static_network_rules();
    }

    /// Stops one background context. A disabled or removed extension keeps no
    /// listeners and no state, and a reload starts its worker life again.
    pub fn stop_background(&self, id: &str) {
        self.prompts.borrow_mut().retain(|prompt| prompt.extension_id != id);
        self.backgrounds.borrow_mut().forget(id);
    }

    /// The generation of the current or last background context of `id`. A
    /// callback or answer that names an older generation is stale.
    pub fn background_generation(&self, id: &str) -> u64 {
        self.backgrounds.borrow().generation(id)
    }

    pub fn stop_backgrounds(&self) {
        self.backgrounds.borrow_mut().stop_all();
    }

    /// Stops service workers that have been idle. Their installed-version
    /// marker stays, so the next event wakes them without install/activate.
    pub fn stop_idle_backgrounds(&self, idle_for: std::time::Duration) -> Vec<String> {
        self.backgrounds.borrow_mut().stop_idle_workers(idle_for)
    }

    pub fn has_running_service_workers(&self) -> bool {
        self.backgrounds.borrow().has_running_service_workers()
    }

    pub fn background_state(&self, id: &str) -> runtime::State {
        self.backgrounds.borrow().state(id)
    }

    pub fn is_background_running(&self, id: &str) -> bool {
        self.backgrounds.borrow().is_running(id)
    }

    pub fn background_ids(&self) -> Vec<String> {
        self.backgrounds.borrow().ids()
    }

    /// Drains the calls of a context and answers the storage ones.
    ///
    /// `runtime.sendMessage` and `tabs.sendMessage` need the tab model, so they
    /// go back to the caller with their ids.
    pub fn background_step(&self, id: &str) -> Result<Vec<Call>, String> {
        let calls = self.backgrounds.borrow_mut().drain(id)?;
        let mut waiting = Vec::new();
        for call in calls {
            let argument = |index: usize| call.args.get(index).cloned().unwrap_or(Value::Null);
            match call.api.as_str() {
                "storage.local.get" | "storage.sync.get" => {
                    let value = self.storage_get(id, &argument(0));
                    self.background_answer(id, &call.request_id, true, &value)?;
                }
                "storage.local.set" | "storage.sync.set" => {
                    match self.storage_set_in(id, area_of(&call.api), &argument(0)) {
                        Ok(()) => self.background_answer(id, &call.request_id, true, &Value::Null)?,
                        Err(message) => {
                            self.background_answer(id, &call.request_id, false, &json!({ "message": message }))?
                        }
                    }
                }
                "storage.local.remove" | "storage.sync.remove" => {
                    match self.storage_remove_in(id, area_of(&call.api), &argument(0)) {
                        Ok(()) => self.background_answer(id, &call.request_id, true, &Value::Null)?,
                        Err(message) => {
                            self.background_answer(id, &call.request_id, false, &json!({ "message": message }))?
                        }
                    }
                }
                "storage.local.clear" | "storage.sync.clear" => {
                    match self.storage_clear_in(id, area_of(&call.api)) {
                        Ok(()) => self.background_answer(id, &call.request_id, true, &Value::Null)?,
                        Err(message) => {
                            self.background_answer(id, &call.request_id, false, &json!({ "message": message }))?
                        }
                    }
                }
                // G6.5: the permission calls of a background context. They are
                // answered from the same model the content-script bridge uses.
                "permissions.contains" => {
                    match self.permissions_contain(id, &argument(0)) {
                        Ok(answer) => self.background_answer(
                            id,
                            &call.request_id,
                            true,
                            &Value::Bool(answer),
                        )?,
                        Err(message) => self.background_answer(
                            id,
                            &call.request_id,
                            false,
                            &json!({ "message": message }),
                        )?,
                    }
                }
                "permissions.getAll" => match self.permissions_get_all(id) {
                    Ok(value) => self.background_answer(id, &call.request_id, true, &value)?,
                    Err(message) => self.background_answer(
                        id,
                        &call.request_id,
                        false,
                        &json!({ "message": message }),
                    )?,
                },
                "permissions.request" => {
                    let target = PromptTarget::Background {
                        request_id: call.request_id.clone(),
                    };
                    match self.request_permissions(id, target, &argument(0)) {
                        // The user answers later; the call stays open until then.
                        Ok(RequestOutcome::Ask) => {}
                        Ok(RequestOutcome::Granted) => self.background_answer(
                            id,
                            &call.request_id,
                            true,
                            &Value::Bool(true),
                        )?,
                        Err(message) => self.background_answer(
                            id,
                            &call.request_id,
                            false,
                            &json!({ "message": message }),
                        )?,
                    }
                }
                "permissions.remove" => match self.revoke_permissions(id, &argument(0)) {
                    Ok(_) => self.background_answer(
                        id,
                        &call.request_id,
                        true,
                        &Value::Bool(true),
                    )?,
                    Err(message) => self.background_answer(
                        id,
                        &call.request_id,
                        false,
                        &json!({ "message": message }),
                    )?,
                },
                _ => waiting.push(call),
            }
        }
        self.flush_worker_markers();
        Ok(waiting)
    }

    // ---------------------------------------------------------- permissions

    /// The permission sets of one extension, joined with the manifest it asks
    /// with. The manifest is read from the installed copy, so the optional
    /// permissions are the ones on disk now, not a copy from installation.
    fn grants_for(&self, id: &str) -> Result<permissions::Grants, String> {
        let entry = self
            .get(id)
            .ok_or_else(|| format!("no extension with the id {id} is installed"))?;
        let manifest = manifest::read_from(PathBuf::from(&entry.directory).as_path())
            .map_err(|error| format!("cannot read its manifest: {error}"))?;
        Ok(permissions::Grants {
            required: entry.permissions,
            required_origins: entry.host_permissions,
            optional: manifest.optional_permissions,
            optional_origins: manifest.optional_host_permissions,
            granted: entry.granted_permissions,
            granted_origins: entry.granted_host_permissions,
        })
    }

    /// What the Extension Manager shows for one extension.
    pub fn permission_report(&self, id: &str) -> Result<PermissionReport, String> {
        let name = self
            .get(id)
            .ok_or_else(|| format!("no extension with the id {id} is installed"))?
            .name;
        let grants = self.grants_for(id)?;
        Ok(PermissionReport {
            name,
            required: grants.required,
            required_origins: grants.required_origins,
            optional: grants.optional,
            optional_origins: grants.optional_origins,
            granted: grants.granted,
            granted_origins: grants.granted_origins,
        })
    }

    /// `permissions.contains`.
    pub fn permissions_contain(&self, id: &str, request: &Value) -> Result<bool, String> {
        let request = permissions::Request::parse(request)?;
        Ok(self.grants_for(id)?.contains(&request))
    }

    /// `permissions.getAll`.
    pub fn permissions_get_all(&self, id: &str) -> Result<Value, String> {
        Ok(self.grants_for(id)?.all())
    }

    /// The first step of `permissions.request`: it never grants anything.
    ///
    /// It says whether the extension holds the request already, and otherwise
    /// queues a question for the user. A name the manifest does not offer as
    /// optional is refused here, so a script cannot invent a permission.
    pub fn request_permissions(
        &self,
        id: &str,
        target: PromptTarget,
        request: &Value,
    ) -> Result<RequestOutcome, String> {
        let name = self
            .get(id)
            .ok_or_else(|| format!("no extension with the id {id} is installed"))?
            .name;
        let request = permissions::Request::parse(request)?;
        let missing = self.grants_for(id)?.additions(&request)?;
        if missing.is_empty() {
            return Ok(RequestOutcome::Granted);
        }
        tracing::debug!(%id, missing = ?missing, "extension asks for optional permissions");
        let mut prompts = self.prompts.borrow_mut();
        if prompts.len() >= 8 {
            return Err("too many permission questions are waiting for the user".to_string());
        }
        let generation = if matches!(&target, PromptTarget::Background { .. }) {
            self.background_generation(id)
        } else {
            0
        };
        prompts.push(PermissionPrompt {
            extension_id: id.to_string(),
            name,
            request: missing,
            generation,
            target,
        });
        Ok(RequestOutcome::Ask)
    }

    /// Gives the extension what the user approved, and answers the call that
    /// asked.
    ///
    /// A queued background call is answered here. A call from a page comes
    /// back as `Some(value)`, because only [`crate::window`] can answer a page.
    pub fn settle_permission_prompt(
        &self,
        prompt: &PermissionPrompt,
        allow: bool,
    ) -> Result<Option<Value>, String> {
        // A background question belongs to one worker generation. If that
        // worker was stopped or replaced, the old answer grants nothing.
        if matches!(&prompt.target, PromptTarget::Background { .. })
            && prompt.generation != 0
            && (prompt.generation != self.background_generation(&prompt.extension_id)
                || !self.is_background_running(&prompt.extension_id))
        {
            self.prompts
                .borrow_mut()
                .retain(|queued| queued != prompt);
            return Ok(None);
        }
        // A question is answered once. A second answer (a dialog that sends its
        // response twice, a click on a question the user already answered)
        // changes nothing, so a late "Allow" cannot grant after a "Deny".
        let key = prompt_key(prompt);
        let already = self.settled.borrow().iter().any(|seen| seen == &key);
        tracing::debug!(%key, allow, already, "extension permission question settled");
        if already {
            return Ok(None);
        }
        {
            let mut settled = self.settled.borrow_mut();
            if settled.len() >= 64 {
                settled.remove(0);
            }
            settled.push(key);
        }
        self.prompts
            .borrow_mut()
            .retain(|queued| queued != prompt);
        let granted = if allow {
            self.apply_grant(&prompt.extension_id, &prompt.request)
        } else {
            Ok(())
        };
        if let PromptTarget::Page { .. } = &prompt.target {
            return match granted {
                Ok(()) => Ok(Some(Value::Bool(allow))),
                Err(problem) => Err(problem),
            };
        }
        let PromptTarget::Background { request_id } = &prompt.target else {
            return Ok(None);
        };
        match granted {
            Ok(()) if allow => self.background_answer(
                &prompt.extension_id,
                request_id,
                true,
                &Value::Bool(true),
            )?,
            Ok(()) => self.background_answer(
                &prompt.extension_id,
                request_id,
                false,
                &json!({ "message": "the user denied the permission" }),
            )?,
            Err(problem) => self.background_answer(
                &prompt.extension_id,
                request_id,
                false,
                &json!({ "message": problem }),
            )?,
        }
        Ok(None)
    }

    /// The questions that wait for the user, oldest first. Drained by
    /// [`crate::window`], which shows them.
    pub fn take_permission_prompts(&self) -> Vec<PermissionPrompt> {
        std::mem::take(&mut *self.prompts.borrow_mut())
    }

    /// Puts a question back, for a manager that cannot show it.
    pub fn keep_permission_prompt(&self, prompt: PermissionPrompt) {
        self.prompts.borrow_mut().push(prompt);
    }

    /// `permissions.remove`: takes optional permissions away again.
    ///
    /// A required permission is refused, because the extension cannot work
    /// without it; the user disables the extension instead.
    pub fn revoke_permissions(
        &self,
        id: &str,
        request: &Value,
    ) -> Result<permissions::Request, String> {
        let request = permissions::Request::parse(request)?;
        let gone = self.grants_for(id)?.removals(&request)?;
        if !gone.is_empty() {
            self.apply_removal(id, &gone)?;
        }
        Ok(gone)
    }

    /// Gives one permission name or host pattern to an extension, or takes it
    /// away. The Extension Manager uses this for its switches: the user's own
    /// click is the consent, so no second question is asked.
    pub fn set_permission(&self, id: &str, item: &str, grant: bool) -> Result<(), String> {
        if item.trim().is_empty() {
            return Err("a permission needs a name".to_string());
        }
        let request = if manifest::looks_like_host_permission(item) {
            permissions::Request {
                permissions: Vec::new(),
                origins: vec![item.to_string()],
            }
        } else {
            permissions::Request {
                permissions: vec![item.to_string()],
                origins: Vec::new(),
            }
        };
        if grant {
            self.apply_grant(id, &request)
        } else {
            self.apply_removal(id, &request)
        }
    }

    /// Adds optional permissions to the registry, saves it, and tells the
    /// contexts. `request` must already be checked by [`permissions::Grants`].
    fn apply_grant(&self, id: &str, request: &permissions::Request) -> Result<(), String> {
        let allowed = self.grants_for(id)?.additions(request)?;
        if allowed.is_empty() {
            return Ok(());
        }
        {
            let mut registry = self.registry.borrow_mut();
            let entry = registry
                .get_mut(id)
                .ok_or_else(|| format!("no extension with the id {id} is installed"))?;
            for name in &allowed.permissions {
                if !entry.granted_permissions.iter().any(|have| have == name) {
                    entry.granted_permissions.push(name.clone());
                }
            }
            for origin in &allowed.origins {
                if !entry.granted_host_permissions.iter().any(|have| have == origin) {
                    entry.granted_host_permissions.push(origin.clone());
                }
            }
        }
        self.save()?;
        self.note_event(id, "permissions.onAdded", allowed.to_value());
        Ok(())
    }

    fn apply_removal(&self, id: &str, request: &permissions::Request) -> Result<(), String> {
        let gone = self.grants_for(id)?.removals(request)?;
        if gone.is_empty() {
            return Ok(());
        }
        {
            let mut registry = self.registry.borrow_mut();
            let entry = registry
                .get_mut(id)
                .ok_or_else(|| format!("no extension with the id {id} is installed"))?;
            entry
                .granted_permissions
                .retain(|have| !gone.permissions.iter().any(|name| name == have));
            entry
                .granted_host_permissions
                .retain(|have| !gone.origins.iter().any(|origin| origin == have));
        }
        self.save()?;
        self.note_event(id, "permissions.onRemoved", gone.to_value());
        Ok(())
    }

    pub fn background_answer(
        &self,
        id: &str,
        request_id: &str,
        ok: bool,
        value: &Value,
    ) -> Result<(), String> {
        let result = {
            let mut backgrounds = self.backgrounds.borrow_mut();
            backgrounds.answer(id, request_id, ok, value)
        };
        match result {
            Ok(()) => {
                self.flush_worker_markers();
                Ok(())
            }
            Err(problem) => {
                self.record_error(&format!("ext:{id}"), &problem);
                Err(problem)
            }
        }
    }

    /// Delivers one message to the `runtime.onMessage` listeners of `id`.
    pub fn deliver_to_background(
        &self,
        id: &str,
        message: &Value,
        sender: &Value,
    ) -> Result<Option<Value>, String> {
        if !self.is_background_running(id) {
            match self.ensure_service_worker(id) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(format!("the extension {id} has no running context"));
                }
                Err(problem) => {
                    return Err(format!(
                        "the extension {id} has no running context: {problem}"
                    ));
                }
            }
        }
        let envelope = json!({ "message": message, "sender": sender });
        let delivered = {
            let mut backgrounds = self.backgrounds.borrow_mut();
            backgrounds.deliver_message(id, &envelope)
        };
        match delivered {
            Ok(answer) => {
                self.flush_worker_markers();
                Ok(answer.and_then(|text| serde_json::from_str::<Value>(&text).ok()))
            }
            Err(problem) => Err(problem),
        }
    }

    /// Sends one browser event to the listeners of `id`. A stopped service
    /// worker wakes for the event; a persistent script does not restart.
    pub fn background_event(&self, id: &str, event: &str, payload: &Value) -> Result<(), String> {
        if !self.is_background_running(id) {
            match self.ensure_service_worker(id) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(format!("the extension {id} has no running context"));
                }
                Err(problem) => {
                    return Err(format!(
                        "the extension {id} has no running context: {problem}"
                    ));
                }
            }
        }
        let delivered = {
            let mut backgrounds = self.backgrounds.borrow_mut();
            backgrounds.deliver_event(id, event, payload)
        };
        match delivered {
            Ok(()) => {
                self.flush_worker_markers();
                Ok(())
            }
            Err(problem) => Err(problem),
        }
    }

    // -------------------------------------------------------------- errors

    pub fn record_error(&self, tag: &str, message: &str) {
        let id = tag.strip_prefix("ext:").unwrap_or(tag);
        let mut errors = self.errors.borrow_mut();
        let list = errors.entry(id.to_string()).or_default();
        list.push(message.chars().take(300).collect());
        if list.len() > MAX_ERRORS {
            list.remove(0);
        }
    }

    pub fn errors_for(&self, extension_id: &str) -> Vec<String> {
        self.errors
            .borrow()
            .get(extension_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn has_errors(&self, extension_id: &str) -> bool {
        self.errors
            .borrow()
            .get(extension_id)
            .is_some_and(|list| !list.is_empty())
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use crate::store::testing::scratch;

    #[test]
    fn session_storage_lives_in_memory_only() {
        let root = scratch("session-storage");
        let profile = Rc::new(Profile::open(&root).expect("profile"));
        let extensions = Extensions::new(Registry::default(), profile.clone());
        let id = registry::new_id();

        extensions
            .session_set(&id, &serde_json::json!({ "a": 1, "b": "two" }))
            .expect("set");
        assert_eq!(
            extensions.session_get(&id, &Value::Null)["b"],
            serde_json::json!("two")
        );
        assert_eq!(
            extensions
                .session_get(&id, &serde_json::json!(["a"]))
                .as_object()
                .expect("an object")
                .len(),
            1
        );
        // Nothing reached the profile: a session area is never saved.
        assert!(
            !registry::storage_dir(&profile)
                .join(format!("{id}.json"))
                .exists()
        );
        assert!(Registry::load(&profile).value.is_empty());

        extensions
            .session_remove(&id, &serde_json::json!("a"))
            .expect("remove");
        assert!(
            extensions
                .session_get(&id, &serde_json::json!(["a"]))
                .as_object()
                .expect("an object")
                .is_empty()
        );
        extensions.session_clear(&id);
        assert!(
            extensions
                .session_get(&id, &Value::Null)
                .as_object()
                .expect("an object")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_set_of_keys_is_read_in_the_chrome_shapes() {
        let stored: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "one": 1,
            "two": 2
        }))
        .expect("a map");
        assert_eq!(
            pick(&stored, &Value::Null)["one"],
            serde_json::json!(1)
        );
        assert_eq!(
            pick(&stored, &serde_json::json!("two"))["two"],
            serde_json::json!(2)
        );
        let with_default = pick(&stored, &serde_json::json!({ "two": 0, "three": 3 }));
        assert_eq!(with_default["two"], serde_json::json!(2));
        assert_eq!(with_default["three"], serde_json::json!(3));
    }
}

/// What one injection brought: the scripts to run, and the files its page may
/// load.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Injection {
    pub scripts: Vec<InjectedScript>,
    pub grants: Vec<Grant>,
}

/// G8 M13: one ready-to-run content script body and the world it runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedScript {
    pub extension_id: String,
    pub world: manifest::ScriptWorld,
    pub body: String,
}

impl Injection {
    /// True when the page gets no script at all.
    pub fn is_empty(&self) -> bool {
        self.scripts.is_empty()
    }

    /// How many scripts the page gets (styles count as scripts: each one is
    /// sent as a body to run).
    pub fn len(&self) -> usize {
        self.scripts.len()
    }
}

/// One extension directory that the page of one tab may read, under one token.
/// The engine answers `http://127.0.0.1:<port>/x/<token>/<file>` from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub tab_id: u64,
    pub token: String,
    pub directory: String,
    /// The file patterns the page may load, relative to the directory.
    pub files: Vec<String>,
}

/// The files an extension makes readable to its page: the manifest's web
/// accessible resources, plus the content scripts it already runs there (a
/// script may reload its own file).
pub fn page_files(manifest: &manifest::Manifest, id: &str) -> Vec<String> {
    let mut files = manifest.web_accessible_resources.clone();
    for script in &manifest.content_scripts {
        files.extend(script.js.iter().cloned());
        files.extend(script.css.iter().cloned());
    }
    if let Some(action) = manifest.action.as_ref() {
        files.extend(action.default_icon.values().cloned());
        if let Some(popup) = &action.default_popup {
            files.push(popup.clone());
        }
    }
    files.extend(manifest.icons.values().cloned());
    let _ = id;
    // A pattern may arrive as `/x` from some packs; the engine wants a
    // relative path.
    let mut out: Vec<String> = files
        .into_iter()
        .map(|file| file.trim_start_matches('/').to_string())
        .filter(|file| !file.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The origin of a web page: scheme, host and port, with the default port left
/// out. `None` for a page that has no web origin, which is what a capability
/// token needs.
fn origin_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    Some(format!("{}://{host}{port}", parsed.scheme()))
}

/// Applies the `keys` argument of `storage.*.get`: `null` for everything, a
/// string, an array of names, or an object of default values.
fn pick(stored: &Map<String, Value>, keys: &Value) -> Value {
    match keys {
        Value::Null => Value::Object(stored.clone()),
        Value::String(key) => {
            let mut map = Map::new();
            if let Some(value) = stored.get(key) {
                map.insert(key.clone(), value.clone());
            }
            Value::Object(map)
        }
        Value::Array(_) => {
            let mut map = Map::new();
            for key in string_list(keys) {
                if let Some(value) = stored.get(&key) {
                    map.insert(key, value.clone());
                }
            }
            Value::Object(map)
        }
        Value::Object(defaults) => {
            let mut map = Map::new();
            for (key, default) in defaults {
                map.insert(
                    key.clone(),
                    stored.get(key).cloned().unwrap_or_else(|| default.clone()),
                );
            }
            Value::Object(map)
        }
        _ => Value::Object(Map::new()),
    }
}

/// The keys of `keys` as strings: one string or an array of them.
fn string_list(keys: &Value) -> Vec<String> {
    match keys {
        Value::String(key) => vec![key.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// Reads `paths` under `directory`, joined, capped by `budget`.
///
/// A path escapes the directory only if the manifest was edited after
/// installation; `manifest::path_is_safe` already refused that at install time
/// and refuses it again here.
fn read_files(directory: &Path, paths: &[String], budget: &mut usize) -> String {
    let mut out = String::new();
    for path in paths {
        if !manifest::path_is_safe(path) {
            continue;
        }
        let file = directory.join(path);
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        if text.len() > *budget {
            out.push_str(&text[..*budget]);
            *budget = 0;
            break;
        }
        *budget -= text.len();
        out.push_str(&text);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::scratch;

    fn example(id: &str, directory: &Path) -> InstalledExtension {
        InstalledExtension {
            id: id.to_string(),
            name: "Example".into(),
            version: "1.0.0".into(),
            description: String::new(),
            source: registry::InstallSource::Directory,
            directory: directory.to_string_lossy().into_owned(),
            enabled: true,
            permissions: vec!["storage".into()],
            host_permissions: vec!["http://127.0.0.1:8790/*".into()],
            granted_permissions: Vec::new(),
            granted_host_permissions: Vec::new(),
            manifest_version: 3,
            compatible: true,
            warnings: Vec::new(),
            installed_at: 0,
            developer_mode: true,
            store: None,
            upstream_id: None,
            store_key: None,
            icon: None,
            update: None,
        }
    }

    fn installed(profile: &Profile) -> (Extensions, PathBuf) {
        let root = profile.root().join("extensions");
        let id = "0123456789abcdef0123456789abcdef";
        let directory = root.join(id);
        std::fs::create_dir_all(&directory).expect("directory");
        std::fs::write(
            directory.join("manifest.json"),
            r#"{"manifest_version":3,"name":"Example","version":"1.0.0",
                "permissions":["storage"],
                "content_scripts":[{"matches":["http://127.0.0.1:8790/*"],
                "js":["content.js"],"css":["style.css"]}]}"#,
        )
        .expect("manifest");
        std::fs::write(directory.join("content.js"), "document.title = 'from ext';")
            .expect("js");
        std::fs::write(directory.join("style.css"), "body { background: red }").expect("css");

        let mut registry = Registry::default();
        registry
            .insert(example(id, &directory))
            .expect("inserted");
        let extensions = Extensions::new(registry, Rc::new(profile.clone()));
        (extensions, directory)
    }

    #[test]
    fn a_matching_page_gets_css_then_js_once() {
        let root = scratch("ext-inject");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, _) = installed(&profile);

        let scripts = extensions.scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd);
        assert_eq!(scripts.scripts.len(), 2, "one style and one script");
        assert!(scripts.scripts[0].body.contains("background: red"));
        assert!(scripts.scripts[1].body.contains("from ext"));
        assert!(
            scripts.scripts[1].body.contains("chrome"),
            "the prelude comes first"
        );
        // The page may load the extension's own files, under the token.
        assert_eq!(scripts.grants.len(), 1);
        let grant = &scripts.grants[0];
        assert_eq!(grant.tab_id, 1);
        assert!(grant.files.contains(&"content.js".to_string()));
        assert!(scripts.scripts[1].body.contains(&grant.token));

        assert!(
            extensions.scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd).scripts.is_empty(),
            "a second load event must not inject twice"
        );
        extensions.forget_tab(1);
        assert_eq!(
            extensions.scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd).scripts.len(),
            2,
            "a new document gets the scripts again"
        );
    }

    #[test]
    fn main_world_scripts_and_child_frames_follow_world_and_all_frames() {
        let root = scratch("ext-worlds");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, directory) = installed(&profile);
        std::fs::write(
            directory.join("manifest.json"),
            r#"{"manifest_version":3,"name":"Example","version":"1.0.0",
                "content_scripts":[
                  {"matches":["http://127.0.0.1:8790/*"],"js":["iso.js"]},
                  {"matches":["http://127.0.0.1:8790/frame*"],"js":["main.js"],
                   "css":["style.css"],"all_frames":true,"world":"MAIN"}]}"#,
        )
        .expect("manifest");
        std::fs::write(directory.join("iso.js"), "var iso = 1;").expect("js");
        std::fs::write(directory.join("main.js"), "window.__main = 1;").expect("js");
        std::fs::write(directory.join("style.css"), "body { color: blue }").expect("css");

        let top = extensions.scripts_for(1, "http://127.0.0.1:8790/page.html", RunAt::DocumentEnd);
        assert_eq!(top.scripts.len(), 1);
        assert_eq!(top.scripts[0].world, manifest::ScriptWorld::Isolated);
        assert!(top.scripts[0].body.contains("chrome"));
        assert!(
            !top.scripts[0].body.contains("window.__main"),
            "a child-only script does not run in the top frame"
        );

        // A child frame with all_frames gets the MAIN world script without the
        // extension prelude, and its CSS in the isolated world.
        let child = extensions.scripts_for_frame(
            1,
            7,
            "http://127.0.0.1:8790/frame-a.html",
            RunAt::DocumentEnd,
            true,
        );
        assert_eq!(child.scripts.len(), 2);
        assert_eq!(child.scripts[0].world, manifest::ScriptWorld::Isolated);
        assert!(child.scripts[0].body.contains("color: blue"));
        assert_eq!(child.scripts[1].world, manifest::ScriptWorld::Main);
        assert_eq!(child.scripts[1].body, "window.__main = 1;\n");
        assert!(!child.scripts[1].body.contains("__foxium"), "MAIN has no prelude");
        assert!(
            extensions
                .scripts_for_frame(
                    1,
                    7,
                    "http://127.0.0.1:8790/frame-a.html",
                    RunAt::DocumentEnd,
                    true,
                )
                .is_empty(),
            "one frame stage runs once"
        );
        // A second frame of the same document gets its own run.
        assert_eq!(
            extensions
                .scripts_for_frame(
                    1,
                    8,
                    "http://127.0.0.1:8790/frame-b.html",
                    RunAt::DocumentEnd,
                    true,
                )
                .scripts
                .len(),
            2
        );
        assert!(
            extensions
                .scripts_for_frame(
                    1,
                    9,
                    "http://127.0.0.1:8790/other.html",
                    RunAt::DocumentEnd,
                    true,
                )
                .is_empty(),
            "a non-matching child frame gets nothing"
        );
    }

    #[test]
    fn chrome_and_firefox_extensions_coexist_with_their_own_schemes() {
        let root = scratch("ext-mixed");
        let profile = Profile::open(&root).expect("profile");
        let root_extensions = profile.root().join("extensions");
        let chrome_id = "cccccccccccccccccccccccccccccccc";
        let firefox_id = "ffffffffffffffffffffffffffffffff";
        let chrome_dir = root_extensions.join(chrome_id);
        let firefox_dir = root_extensions.join(firefox_id);
        for dir in [&chrome_dir, &firefox_dir] {
            std::fs::create_dir_all(dir).expect("directory");
            std::fs::write(
                dir.join("manifest.json"),
                r#"{"manifest_version":3,"name":"Mixed","version":"1.0.0",
                    "permissions":["storage"],
                    "content_scripts":[{"matches":["http://127.0.0.1:8790/*"],
                    "js":["content.js"]}]}"#,
            )
            .expect("manifest");
            std::fs::write(dir.join("content.js"), "window.__mixed = chrome.runtime.id;")
                .expect("js");
        }
        // Both manifests have the same name; give the second one its own name
        // so the registry accepts two extensions in one profile.
        std::fs::write(
            firefox_dir.join("manifest.json"),
            r#"{"manifest_version":3,"name":"Mixed Firefox","version":"1.0.0",
                "browser_specific_settings":{"gecko":{"id":"mixed@example.org"}},
                "permissions":["storage"],
                "content_scripts":[{"matches":["http://127.0.0.1:8790/*"],
                "js":["content.js"]}]}"#,
        )
        .expect("firefox manifest");

        let mut chrome = example(chrome_id, &chrome_dir);
        chrome.name = "Mixed Chrome".into();
        chrome.source = registry::InstallSource::Crx;
        let mut firefox = example(firefox_id, &firefox_dir);
        firefox.name = "Mixed Firefox".into();
        firefox.source = registry::InstallSource::Xpi;
        firefox.manifest_version = 3;

        let mut list = Registry::default();
        list.insert(chrome).expect("chrome inserted");
        list.insert(firefox).expect("firefox inserted");
        let extensions = Extensions::new(list, Rc::new(profile));

        let injection =
            extensions.scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd);
        assert_eq!(injection.scripts.len(), 2, "both extensions inject into one page");
        assert_eq!(injection.grants.len(), 2, "each extension gets its own asset token");
        let chrome_script = &injection.scripts[0].body;
        let firefox_script = &injection.scripts[1].body;
        let chrome_token = &injection.grants[0].token;
        let firefox_token = &injection.grants[1].token;
        assert_ne!(chrome_token, firefox_token);
        assert!(
            chrome_script.contains(&format!("chrome-extension://{chrome_token}/")),
            "a Chrome package gets its own scheme"
        );
        assert!(
            firefox_script.contains(&format!("moz-extension://{firefox_token}/")),
            "a Firefox package gets its own scheme"
        );
        assert!(chrome_script.contains(chrome_id));
        assert!(firefox_script.contains(firefox_id));
        assert!(!chrome_script.contains("window.chrome = chrome;"), "no global overwrite");
        assert!(!firefox_script.contains("window.chrome = chrome;"), "no global overwrite");
        assert!(
            chrome_script.contains("window.__foxiumExtChannels")
                && firefox_script.contains("window.__foxiumExtChannels"),
            "both scripts use per-extension channels"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn another_site_and_another_time_get_nothing() {
        let root = scratch("ext-nomatch");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, _) = installed(&profile);
        assert!(extensions
            .scripts_for(1, "http://127.0.0.1:8780/elsewhere.html", RunAt::DocumentEnd)
            .is_empty());
        assert!(extensions
            .scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentStart)
            .is_empty());
    }

    #[test]
    fn a_disabled_extension_runs_nothing() {
        let root = scratch("ext-disabled");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, _) = installed(&profile);
        let id = "0123456789abcdef0123456789abcdef";
        extensions.set_enabled(id, false).expect("disabled");
        assert!(extensions
            .scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd)
            .is_empty());
        extensions.set_enabled(id, true).expect("enabled");
        assert_eq!(
            extensions
                .scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd)
                .len(),
            2
        );
    }

    #[test]
    fn storage_is_per_extension_and_survives_a_reload() {
        let root = scratch("ext-storage");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, _) = installed(&profile);
        let id = "0123456789abcdef0123456789abcdef";

        extensions
            .storage_set(id, &serde_json::json!({"count": 7, "theme": "dark"}))
            .expect("set");
        assert_eq!(
            extensions.storage_get(id, &Value::Null),
            serde_json::json!({"count": 7, "theme": "dark"})
        );
        assert_eq!(
            extensions.storage_get(id, &serde_json::json!("count")),
            serde_json::json!({"count": 7})
        );
        assert_eq!(
            extensions.storage_get(id, &serde_json::json!(["count", "missing"])),
            serde_json::json!({"count": 7})
        );
        assert_eq!(
            extensions.storage_get(id, &serde_json::json!({"count": 0, "size": 3})),
            serde_json::json!({"count": 7, "size": 3})
        );
        assert!(extensions
            .storage_get("ffffffffffffffffffffffffffffffff", &Value::Null)
            .as_object()
            .is_some_and(Map::is_empty));

        extensions
            .storage_remove(id, &serde_json::json!("theme"))
            .expect("remove");
        assert_eq!(
            extensions.storage_get(id, &Value::Null),
            serde_json::json!({"count": 7})
        );

        // A second Extensions on the same profile sees the same file.
        let registry = Registry::load(&profile).value;
        let reloaded = Extensions::new(registry, Rc::new(profile.clone()));
        assert_eq!(
            reloaded.storage_get(id, &serde_json::json!("count")),
            serde_json::json!({"count": 7})
        );
    }

    #[test]
    fn storage_set_needs_an_object() {
        let root = scratch("ext-storage-bad");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, _) = installed(&profile);
        assert!(extensions
            .storage_set(
                "0123456789abcdef0123456789abcdef",
                &serde_json::json!("not an object")
            )
            .is_err());
    }

    /// G6.4: `storage.onChanged` needs the old and the new value, and nothing
    /// for a value that did not change.
    #[test]
    fn a_storage_change_carries_the_old_and_the_new_value() {
        let root = scratch("ext-storage-change");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, _) = installed(&profile);
        let id = "0123456789abcdef0123456789abcdef";

        extensions
            .storage_set(id, &serde_json::json!({ "count": 1 }))
            .expect("a first write");
        let changes = extensions.take_storage_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, id);
        assert_eq!(changes[0].1, "local", "a local write reports the local area");
        assert_eq!(
            changes[0].2,
            serde_json::json!({ "count": { "newValue": 1 } })
        );

        extensions
            .storage_set(id, &serde_json::json!({ "count": 1 }))
            .expect("an unchanged write");
        assert!(
            extensions.take_storage_changes().is_empty(),
            "a value that did not change makes no event"
        );

        extensions
            .storage_set(id, &serde_json::json!({ "count": 2, "other": true }))
            .expect("a second write");
        let changes = extensions.take_storage_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].2,
            serde_json::json!({
                "count": { "oldValue": 1, "newValue": 2 },
                "other": { "newValue": true }
            })
        );

        extensions
            .storage_remove(id, &serde_json::json!(["count", "missing"]))
            .expect("a removal");
        let changes = extensions.take_storage_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].2,
            serde_json::json!({ "count": { "oldValue": 2 } })
        );

        // Another extension keeps its own store and gets its own events.
        extensions
            .storage_set("fedcba9876543210fedcba9876543210", &serde_json::json!({ "count": 9 }))
            .expect("another store");
        let changes = extensions.take_storage_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, "fedcba9876543210fedcba9876543210");
        assert_eq!(
            extensions
                .storage_get(id, &serde_json::json!("count"))
                .get("count"),
            None
        );
    }

    #[test]
    fn errors_are_kept_per_extension_and_bounded() {
        let root = scratch("ext-errors");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, _) = installed(&profile);
        let id = "0123456789abcdef0123456789abcdef";
        extensions.record_error(&format!("ext:{id}"), "boom");
        assert_eq!(extensions.errors_for(id), vec!["boom".to_string()]);
        assert!(!extensions.errors_for("other").len().gt(&0));
        for index in 0..(MAX_ERRORS + 5) {
            extensions.record_error(&format!("ext:{id}"), &format!("error {index}"));
        }
        assert_eq!(extensions.errors_for(id).len(), MAX_ERRORS);
    }

    #[test]
    fn a_temporary_session_keeps_the_saved_list_untouched() {
        let root = scratch("ext-temporary");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, _) = installed(&profile);
        let id = "0123456789abcdef0123456789abcdef";

        // Saved normally, the list reaches the profile.
        extensions.save().expect("save");
        assert_eq!(Registry::load(&profile).value.all().len(), 1);

        // Temporary: a change during the session writes nothing, so the list on
        // disk is the one from before.
        extensions.set_persist(false);
        assert!(!extensions.persists());
        extensions.set_enabled(id, false).expect("disable");
        let on_disk = Registry::load(&profile).value;
        assert_eq!(on_disk.all().len(), 1);
        assert!(on_disk.get(id).expect("still saved").enabled);

        // Turning saving back on writes the session state.
        extensions.set_persist(true);
        extensions.save().expect("save");
        assert!(!Registry::load(&profile).value.get(id).expect("saved").enabled);
    }

    #[test]
    fn a_start_and_an_end_script_both_run_once() {
        let root = scratch("ext-stages");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, directory) = installed(&profile);
        std::fs::write(
            directory.join("manifest.json"),
            r#"{"manifest_version":3,"name":"Example","version":"1.0.0",
                "content_scripts":[
                  {"matches":["http://127.0.0.1:8790/*"],"js":["start.js"],"run_at":"document_start"},
                  {"matches":["http://127.0.0.1:8790/*"],"js":["end.js"],"run_at":"document_end"}]}"#,
        )
        .expect("manifest");
        std::fs::write(directory.join("start.js"), "var start = 1;").expect("js");
        std::fs::write(directory.join("end.js"), "var end = 1;").expect("js");

        let at_start = extensions.scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentStart);
        assert_eq!(at_start.len(), 1);
        assert!(at_start.scripts[0].body.contains("var start = 1;"));

        // The end stage still runs, although the extension already ran at the
        // start of this document.
        let at_end = extensions.scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd);
        assert_eq!(at_end.len(), 1);
        assert!(at_end.scripts[0].body.contains("var end = 1;"));
        assert!(
            extensions
                .scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd)
                .is_empty(),
            "no stage runs twice in one document"
        );
        // Each grant has its own token, and every script of the document can
        // use the files of its extension.
        assert_eq!(at_start.grants.len(), 1);
        assert_eq!(at_end.grants.len(), 1);
        assert_ne!(at_start.grants[0].token, at_end.grants[0].token);
    }

    #[test]
    fn a_missing_manifest_is_reported_not_injected() {
        let root = scratch("ext-broken");
        let profile = Profile::open(&root).expect("profile");
        let (extensions, directory) = installed(&profile);
        std::fs::remove_file(directory.join("manifest.json")).expect("removed");
        assert!(extensions
            .scripts_for(1, "http://127.0.0.1:8790/alpha.html", RunAt::DocumentEnd)
            .is_empty());
        assert!(extensions.has_errors("0123456789abcdef0123456789abcdef"));
    }

    /// Update 4: the pending event queue is bounded; when full the oldest
    /// event goes and the queue is drained completely by one tick.
    #[test]
    fn the_pending_event_queue_is_bounded_and_drops_the_oldest() {
        let root = scratch("ext-event-queue");
        let profile = Profile::open(&root).expect("profile");
        let extensions = Extensions::new(Registry::default(), Rc::new(profile));
        for index in 0..70 {
            extensions.note_event("aaaa", "alarms.onAlarm", json!({ "index": index }));
        }
        let events = extensions.take_events();
        assert_eq!(events.len(), 64);
        assert_eq!(events.first().expect("an event").2["index"], 6);
        assert_eq!(events.last().expect("an event").2["index"], 69);
        assert!(extensions.take_events().is_empty(), "the queue was drained");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Update 4: a marker is trimmed and a missing or oversized marker is
    /// treated as absent, so the lifecycle runs again safely.
    #[test]
    fn a_large_or_trimmed_worker_marker_is_read_safely() {
        let root = scratch("ext-marker-read");
        let profile = Profile::open(&root).expect("profile");
        let id = "0123456789abcdef0123456789abcdef";
        let marker = worker_marker_path(&profile, id);
        std::fs::create_dir_all(marker.parent().expect("a parent")).expect("the marker folder");
        assert_eq!(read_worker_marker(&profile, id), None, "a missing marker");
        std::fs::write(&marker, " 1.2.3 \n").expect("a marker");
        assert_eq!(read_worker_marker(&profile, id).as_deref(), Some("1.2.3"));
        std::fs::write(&marker, "x".repeat(MAX_MARKER_BYTES as usize + 1))
            .expect("a large marker");
        assert_eq!(read_worker_marker(&profile, id), None, "an oversized marker");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// G6.5: the permission model of the browser process, without a JavaScript
/// engine. Every test here uses a disposable profile.
#[cfg(test)]
mod permission_tests {
    use super::*;
    use crate::store::testing::scratch;

    const ID: &str = "aaaabbbbccccddddeeeeffff00001111";

    /// An extension with one required permission, one required host pattern,
    /// two optional API permissions and one optional host pattern.
    fn instance(name: &str) -> (Extensions, Rc<Profile>) {
        let root = scratch(name);
        let profile = Profile::open(&root).expect("a profile");
        let directory = profile.root().join("extensions").join(ID);
        std::fs::create_dir_all(&directory).expect("a directory");
        std::fs::write(
            directory.join("manifest.json"),
            r#"{"manifest_version":3,"name":"Optional","version":"1.0",
                "permissions":["storage"],
                "host_permissions":["http://127.0.0.1:8790/*"],
                "optional_permissions":["tabs","notifications"],
                "optional_host_permissions":["https://example.com/*"]}"#,
        )
        .expect("a manifest");
        let mut registry = Registry::default();
        registry
            .insert(InstalledExtension {
                id: ID.to_string(),
                name: "Optional".to_string(),
                version: "1.0".to_string(),
                description: String::new(),
                source: registry::InstallSource::Directory,
                directory: directory.to_string_lossy().into_owned(),
                enabled: true,
                permissions: vec!["storage".into()],
                host_permissions: vec!["http://127.0.0.1:8790/*".into()],
                granted_permissions: Vec::new(),
                granted_host_permissions: Vec::new(),
                manifest_version: 3,
                compatible: true,
                warnings: Vec::new(),
                installed_at: 0,
                developer_mode: true,
                store: None,
                upstream_id: None,
                store_key: None,
                icon: None,
                update: None,
            })
            .expect("an install");
        let profile = Rc::new(profile);
        (Extensions::new(registry, profile.clone()), profile)
    }

    fn ask(tag: &str) -> PromptTarget {
        PromptTarget::Background {
            request_id: tag.to_string(),
        }
    }

    #[test]
    fn the_report_separates_required_from_optional() {
        let (extensions, _) = instance("perm-report");
        let report = extensions.permission_report(ID).expect("a report");
        assert_eq!(report.name, "Optional");
        assert_eq!(report.required, vec!["storage"]);
        assert_eq!(report.required_origins, vec!["http://127.0.0.1:8790/*"]);
        assert_eq!(report.optional, vec!["tabs", "notifications"]);
        assert_eq!(report.optional_origins, vec!["https://example.com/*"]);
        assert!(report.granted.is_empty());
        assert!(report.has_optional());
        assert!(extensions.permission_report("missing").is_err());
    }

    #[test]
    fn contains_sees_only_what_the_user_has_granted() {
        let (extensions, _) = instance("perm-contains");
        let holds = |request: Value| {
            extensions
                .permissions_contain(ID, &request)
                .expect("an answer")
        };
        assert!(holds(json!({ "permissions": ["storage"] })));
        assert!(holds(json!({ "origins": ["http://127.0.0.1:8790/*"] })));
        assert!(!holds(json!({ "permissions": ["tabs"] })));
        assert!(!holds(json!({ "origins": ["https://example.com/*"] })));
        // A name the manifest never offered is not contained either.
        assert!(!holds(json!({ "permissions": ["bookmarks"] })));
        // A request that is not an object is refused, not answered with false.
        assert!(extensions.permissions_contain(ID, &json!("tabs")).is_err());
        assert!(extensions.permissions_contain("missing", &json!({})).is_err());

        assert_eq!(
            extensions.permissions_get_all(ID).expect("all"),
            json!({
                "permissions": ["storage"],
                "origins": ["http://127.0.0.1:8790/*"],
            })
        );
    }

    #[test]
    fn a_request_waits_for_the_user_and_never_grants_itself() {
        let (extensions, profile) = instance("perm-request");
        let request = json!({ "permissions": ["tabs"], "origins": ["https://example.com/*"] });
        assert_eq!(
            extensions
                .request_permissions(ID, ask("r1"), &request)
                .expect("an outcome"),
            RequestOutcome::Ask
        );
        // Nothing is granted yet: the call waits.
        assert!(
            !extensions
                .permissions_contain(ID, &json!({ "permissions": ["tabs"] }))
                .unwrap()
        );
        let prompts = extensions.take_permission_prompts();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].name, "Optional");
        assert_eq!(prompts[0].extension_id, ID);
        assert!(prompts[0].request.permissions == vec!["tabs"]);
        assert!(prompts[0].request.origins == vec!["https://example.com/*"]);

        // The user says yes.
        assert_eq!(
            extensions
                .settle_permission_prompt(&prompts[0], true)
                .expect("an answer"),
            None,
            "a background call is answered by the host"
        );
        assert!(
            extensions
                .permissions_contain(ID, &json!({ "permissions": ["tabs"] }))
                .unwrap()
        );
        assert!(
            extensions
                .permissions_contain(ID, &json!({ "origins": ["https://example.com/*"] }))
                .unwrap()
        );
        // It reached the profile, so it survives a restart.
        let saved = Registry::load(&profile).value;
        let entry = saved.get(ID).expect("the entry");
        assert_eq!(entry.granted_permissions, vec!["tabs"]);
        assert_eq!(
            entry.granted_host_permissions,
            vec!["https://example.com/*"]
        );
        // The contexts hear about it.
        let events = extensions.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1, "permissions.onAdded");
        assert_eq!(events[0].2["permissions"], json!(["tabs"]));
        // The prompt is gone, so it is never asked twice.
        assert!(extensions.take_permission_prompts().is_empty());
    }

    /// A question is answered once: a late "Allow" after a "Deny" must not
    /// grant anything (seen with a real dialog during the G6.5 GUI test).
    #[test]
    fn a_second_answer_to_one_question_changes_nothing() {
        let (extensions, _) = instance("perm-once");
        extensions
            .request_permissions(ID, ask("r0"), &json!({ "permissions": ["tabs"] }))
            .expect("an outcome");
        let prompts = extensions.take_permission_prompts();
        extensions
            .settle_permission_prompt(&prompts[0], false)
            .expect("a denial");
        assert_eq!(
            extensions
                .settle_permission_prompt(&prompts[0], true)
                .expect("a late answer"),
            None
        );
        assert!(
            !extensions
                .permissions_contain(ID, &json!({ "permissions": ["tabs"] }))
                .unwrap(),
            "a late Allow must not grant"
        );
    }

    #[test]
    fn a_denied_request_grants_nothing_and_answers_false() {
        let (extensions, profile) = instance("perm-deny");
        extensions
            .request_permissions(ID, ask("r2"), &json!({ "permissions": ["tabs"] }))
            .expect("an outcome");
        let prompts = extensions.take_permission_prompts();
        assert_eq!(
            extensions
                .settle_permission_prompt(&prompts[0], false)
                .expect("an answer"),
            None
        );
        assert!(
            !extensions
                .permissions_contain(ID, &json!({ "permissions": ["tabs"] }))
                .unwrap()
        );
        assert!(
            extensions
                .get(ID)
                .expect("the entry")
                .granted_permissions
                .is_empty()
        );
        // Nothing changed, so nothing was written either.
        assert!(Registry::load(&profile).value.is_empty());
        assert!(extensions.take_events().is_empty());
    }

    #[test]
    fn a_request_for_a_permission_the_manifest_does_not_offer_is_refused() {
        let (extensions, _) = instance("perm-refuse");
        let error = extensions
            .request_permissions(ID, ask("r3"), &json!({ "permissions": ["bookmarks"] }))
            .expect_err("a permission it cannot ask for");
        assert!(error.contains("cannot be requested"), "{error}");
        assert!(extensions.take_permission_prompts().is_empty());
        // One it holds already needs no question at all.
        assert_eq!(
            extensions
                .request_permissions(ID, ask("r4"), &json!({ "permissions": ["storage"] }))
                .expect("an outcome"),
            RequestOutcome::Granted
        );
        assert!(extensions.take_permission_prompts().is_empty());
    }

    #[test]
    fn a_required_permission_cannot_be_removed_and_an_optional_one_can() {
        let (extensions, _) = instance("perm-remove");
        extensions
            .request_permissions(ID, ask("r5"), &json!({ "permissions": ["tabs"] }))
            .expect("an outcome");
        let prompts = extensions.take_permission_prompts();
        extensions
            .settle_permission_prompt(&prompts[0], true)
            .expect("an answer");
        let _ = extensions.take_events();

        let error = extensions
            .revoke_permissions(ID, &json!({ "permissions": ["storage"] }))
            .expect_err("a required permission");
        assert!(error.contains("cannot be removed"), "{error}");

        let gone = extensions
            .revoke_permissions(ID, &json!({ "permissions": ["tabs"] }))
            .expect("a removal");
        assert_eq!(gone.permissions, vec!["tabs"]);
        assert!(
            !extensions
                .permissions_contain(ID, &json!({ "permissions": ["tabs"] }))
                .unwrap()
        );
        let events = extensions.take_events();
        assert_eq!(events[0].1, "permissions.onRemoved");
        assert_eq!(events[0].2["permissions"], json!(["tabs"]));
    }

    #[test]
    fn the_manager_switch_grants_and_revokes_one_item() {
        let (extensions, profile) = instance("perm-switch");
        extensions
            .set_permission(ID, "notifications", true)
            .expect("a grant");
        assert!(
            extensions
                .permissions_contain(ID, &json!({ "permissions": ["notifications"] }))
                .unwrap()
        );
        assert_eq!(
            Registry::load(&profile)
                .value
                .get(ID)
                .expect("the entry")
                .granted_permissions,
            vec!["notifications"]
        );
        // A second grant changes nothing and adds no event.
        let _ = extensions.take_events();
        extensions
            .set_permission(ID, "notifications", true)
            .expect("a second grant");
        assert!(extensions.take_events().is_empty());

        // A host pattern goes through the same switch.
        extensions
            .set_permission(ID, "https://example.com/*", true)
            .expect("a host grant");
        assert!(
            extensions
                .permissions_contain(ID, &json!({ "origins": ["https://example.com/*"] }))
                .unwrap()
        );
        extensions
            .set_permission(ID, "https://example.com/*", false)
            .expect("a host removal");
        assert!(
            !extensions
                .permissions_contain(ID, &json!({ "origins": ["https://example.com/*"] }))
                .unwrap()
        );
        // The switch cannot invent a permission either.
        assert!(extensions.set_permission(ID, "bookmarks", true).is_err());
        assert!(extensions.set_permission(ID, "", true).is_err());
    }

    #[test]
    fn the_granted_set_changes_what_a_context_may_use() {
        let (extensions, _) = instance("perm-effective");
        let plan = extensions
            .get(ID)
            .expect("the entry")
            .effective_permissions();
        assert_eq!(plan, vec!["storage"]);
        extensions.set_permission(ID, "tabs", true).expect("a grant");
        assert_eq!(
            extensions
                .get(ID)
                .expect("the entry")
                .effective_permissions(),
            vec!["storage", "tabs"]
        );
    }
}

#[cfg(test)]
mod integration_state_tests {
    use super::*;
    use crate::store::testing::scratch;

    fn fresh(name: &str) -> (Rc<Profile>, Extensions) {
        let root = scratch(name);
        let profile = Rc::new(Profile::open(&root).expect("a profile"));
        let extensions = Extensions::new(Registry::default(), profile.clone());
        (profile, extensions)
    }

    #[test]
    fn a_menu_item_belongs_to_one_extension_and_goes_with_it() {
        let (_, extensions) = fresh("menus");
        let root = extensions
            .menu_create(
                "aaaa",
                &json!({ "id": "top", "title": "Top", "contexts": ["page"] }),
            )
            .expect("a root item");
        extensions
            .menu_create(
                "aaaa",
                &json!({ "title": "Child", "parentId": root, "contexts": ["selection"] }),
            )
            .expect("a child item");
        // The same id in another extension is a different item.
        extensions
            .menu_create("bbbb", &json!({ "id": "top", "title": "Other" }))
            .expect("the same id in another extension");
        assert_eq!(extensions.menu_items_of("aaaa").len(), 2);
        assert_eq!(extensions.menu_items_of("bbbb").len(), 1);
        assert_eq!(extensions.menu_item("aaaa", "top").unwrap().title, "Top");
        extensions
            .menu_update("aaaa", "top", &json!({ "title": "Top two" }))
            .expect("an update");
        assert_eq!(extensions.menu_item("aaaa", "top").unwrap().title, "Top two");
        // A parent takes its children with it.
        extensions.menu_remove("aaaa", "top").expect("a removal");
        assert!(extensions.menu_item("aaaa", "top").is_none());
        assert!(extensions.menu_items_of("aaaa").is_empty());
        assert_eq!(extensions.menu_items_of("bbbb").len(), 1);
        // An empty registry enables nothing, so the menu shows nothing.
        assert!(extensions.menu_items().is_empty());
        extensions.menu_remove_all("bbbb");
        assert!(extensions.menu_items().is_empty());
        // A missing parent is refused, not silently dropped.
        assert!(
            extensions
                .menu_create("cccc", &json!({ "title": "x", "parentId": "none" }))
                .is_err()
        );
    }

    #[test]
    fn an_alarm_fires_once_and_a_repeating_one_comes_back() {
        let (_, extensions) = fresh("alarms");
        let now = crate::store::now_ms();
        extensions
            .alarm_create("aaaa", "one", &json!({ "when": now - 1000 }))
            .expect("a one-shot alarm");
        extensions
            .alarm_create(
                "aaaa",
                "repeat",
                &json!({ "when": now - 1000, "periodInMinutes": 1 }),
            )
            .expect("a repeating alarm");
        assert_eq!(extensions.alarm_list("aaaa").len(), 2);
        let due = extensions.take_due_alarms(now + 10);
        assert_eq!(due.len(), 2);
        assert_eq!(extensions.alarm_get("aaaa", "one"), None);
        let repeat = extensions.alarm_get("aaaa", "repeat").expect("still there");
        assert!(repeat.scheduled_time > now + 10);
        // A second alarm with the same name replaces the first.
        extensions
            .alarm_create("aaaa", "one", &json!({ "delayInMinutes": 5 }))
            .expect("a replacement");
        assert_eq!(extensions.alarm_list("aaaa").len(), 2);
        assert!(extensions.alarm_clear("aaaa", "one"));
        assert!(!extensions.alarm_clear("aaaa", "one"));
        assert!(extensions.alarm_clear_all("aaaa"));
        assert!(extensions.alarm_list("aaaa").is_empty());
        // A call without a time is refused.
        assert!(extensions.alarm_create("aaaa", "bad", &json!({})).is_err());
    }

    #[test]
    fn dynamic_scripts_are_kept_in_the_profile() {
        let (profile, extensions) = fresh("dynamic-scripts");
        extensions
            .register_scripts(
                "aaaa",
                &json!([{
                    "id": "one",
                    "matches": ["https://example.test/*"],
                    "js": ["content.js"],
                    "runAt": "document_end"
                }]),
            )
            .expect("a registration");
        assert_eq!(extensions.registered_scripts("aaaa").len(), 1);
        // The same id is refused.
        assert!(
            extensions
                .register_scripts(
                    "aaaa",
                    &json!([{ "id": "one", "matches": ["https://example.test/*"], "js": ["x.js"] }])
                )
                .is_err()
        );
        // A new browser run reads it back, because it is persistent.
        let reopened = Extensions::new(Registry::default(), profile.clone());
        let scripts = reopened.registered_scripts("aaaa");
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0].js, vec!["content.js".to_string()]);
        reopened
            .unregister_scripts("aaaa", &json!({ "ids": ["one"] }))
            .expect("an unregistration");
        assert!(reopened.registered_scripts("aaaa").is_empty());
        assert!(!registered_path(&profile, "aaaa").exists());
    }

    #[test]
    fn network_rules_are_owned_kept_and_removed() {
        let (profile, extensions) = fresh("network-rules");
        let rule = json!({
            "id": 1,
            "priority": 2,
            "action": { "type": "block" },
            "condition": { "urlFilter": "||ads.test^" }
        });
        extensions
            .update_dynamic_rules("aaaa", &json!([rule]), &Value::Null)
            .expect("a rule");
        let compiled = extensions.compiled_network_rules();
        assert_eq!(compiled.len(), 1);
        assert!(compiled[0].starts_with("b\tdomain\tads.test"), "{compiled:?}");
        // A second browser run reads the saved rule set.
        let reopened = Extensions::new(Registry::default(), profile.clone());
        assert_eq!(reopened.dynamic_rules("aaaa").len(), 1);
        assert_eq!(reopened.compiled_network_rules().len(), 1);
        // A rule of one extension never appears as another's.
        assert!(reopened.dynamic_rules("bbbb").is_empty());
        reopened
            .update_dynamic_rules("aaaa", &Value::Null, &json!([1]))
            .expect("a removal");
        assert!(reopened.compiled_network_rules().is_empty());
        assert!(!network_path(&profile, "aaaa").exists());
    }

    #[test]
    fn the_action_state_is_per_tab_where_chrome_makes_it_per_tab() {
        let (_, extensions) = fresh("action-state");
        extensions.set_badge("aaaa", "3");
        extensions.set_badge_color("aaaa", "#123456");
        extensions.set_action_title("aaaa", "Counted");
        extensions.set_action_icon("aaaa", Some("icon.png".into()));
        let state = extensions.action_state("aaaa");
        assert_eq!(state.badge, "3");
        assert_eq!(state.badge_color, "#123456");
        assert_eq!(state.title, "Counted");
        assert_eq!(state.icon.as_deref(), Some("icon.png"));
        assert!(extensions.action_enabled("aaaa", 1));
        extensions.set_action_enabled("aaaa", Some(2), false);
        assert!(extensions.action_enabled("aaaa", 1));
        assert!(!extensions.action_enabled("aaaa", 2));
        extensions.set_action_enabled("aaaa", None, false);
        assert!(!extensions.action_enabled("aaaa", 1));
        extensions.set_action_enabled("aaaa", None, true);
        assert!(extensions.action_enabled("aaaa", 1));
        assert!(!extensions.page_action_shown("aaaa", 1));
        extensions.show_page_action("aaaa", 1, true);
        assert!(extensions.page_action_shown("aaaa", 1));
        assert!(!extensions.page_action_shown("aaaa", 2));
        extensions.show_page_action("aaaa", 1, false);
        assert!(!extensions.page_action_shown("aaaa", 1));
    }
}
