//! G6.4: the extension runtime manager.
//!
//! One [`Realm`] per running extension, plus the states a context goes through.
//! The manager owns the contexts and nothing else: the browser process answers
//! the calls that come out of them, and the message router lives in
//! [`crate::window`] and [`crate::extension_host`].
//!
//! ```text
//! Stopped -> Starting -> Running -> Stopping -> Stopped
//!                 \-> Failed
//! ```
//!
//! What actually runs today:
//!
//! - **Background context (MV2, `background.scripts`)**: PASS. The scripts run
//!   in a global of the extension's own, in the browser process.
//! - **`background.page`**: PARTIAL. The page's own scripts run, but there is no
//!   HTML document: no DOM, no `document`, no `<script>` element. The VM reads
//!   the scripts it names and runs them.
//! - **`background.service_worker` (MV3)**: G8 Update 3. The worker runs in a
//!   plain SpiderMonkey global without a DOM, with `self`, `install` and
//!   `activate` events, `waitUntil`, event wake-up after an idle stop and a
//!   30-second idle timeout. `importScripts` is not part of this update.
//! - **Extension documents (popup, options)**: NOT IMPLEMENTED. Loading HTML
//!   needs a Servo WebView, which this milestone did not force into the app.
//!
//! The distinction matters more than the enum: a manager that can name a
//! context type does not thereby support it.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::extensions::realm::Realm;

/// Whether the browser starts a background context by itself.
///
/// **On**, since G6.4.1. A context needs a **job queue**: without one,
/// `Promise.resolve(1).then(...)` faults in `js::GetIncumbentGlobalRepresentative`,
/// which reads `cx->jobQueue` without a null check. `realm::start` now gives the
/// context a queue of the embedder's own, exactly as Servo does, and the context
/// runs its jobs before each script returns. See
/// `docs/G6_4_1_SPIDERMONKEY_PROMISES.md` and `docs/G6_4_1_RESULTS.md`.
///
/// A start is isolated: one extension that fails is recorded as failed and the
/// other extensions still run.
pub const START_AT_BROWSER_START: bool = true;

/// The largest background script this build runs, in bytes.
const MAX_BACKGROUND_BYTES: usize = 1024 * 1024;
/// The most scripts one manifest may name.
const MAX_BACKGROUND_SCRIPTS: usize = 32;

/// Where a context is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Stopped,
    Starting,
    Running,
    Stopping,
    /// It could not start, or it threw while the browser started it. The reason
    /// is kept for the extension manager.
    Failed(String),
}

impl State {
    pub fn label(&self) -> &'static str {
        match self {
            State::Stopped => "stopped",
            State::Starting => "starting",
            State::Running => "running",
            State::Stopping => "stopping",
            State::Failed(_) => "failed",
        }
    }
}

/// One call of a background context that the browser must answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// The id the prelude gave it; the answer goes back with the same id.
    pub request_id: String,
    /// `storage.local.get`, `runtime.sendMessage`, `tabs.sendMessage`, …
    pub api: String,
    pub args: Value,
}

/// The scripts of one background context, as the browser read them.
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundScript {
    /// The path inside the extension, for error messages.
    pub name: String,
    pub code: String,
}

/// Persistent background scripts, or a Manifest V3 service worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundKind {
    Persistent,
    ServiceWorker,
}

/// The idle timeout of a service worker, as in Chrome.
pub const SERVICE_WORKER_IDLE: Duration = Duration::from_secs(30);

/// What one extension asks to run while the browser is open.
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundPlan {
    pub id: String,
    pub permissions: Vec<String>,
    /// The manifest as JSON text, for `runtime.getManifest()`.
    pub manifest: String,
    /// The package's extension scheme: `chrome-extension` or `moz-extension`.
    pub scheme: String,
    pub scripts: Vec<BackgroundScript>,
    pub kind: BackgroundKind,
}

/// Where a service worker is in its install/activate life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerPhase {
    Installing,
    Activating,
    Running,
}

/// The contexts of every running extension.
pub struct RuntimeManager {
    realms: HashMap<String, Realm>,
    states: HashMap<String, State>,
    /// Which extensions had `runtime.onStartup` after this browser started.
    started_this_session: Vec<String>,
    /// The kind of each background context this browser run has started.
    kinds: HashMap<String, BackgroundKind>,
    /// Service workers whose install and activate events already ran for this
    /// installed version. Kept across an idle stop, cleared on a new version or
    /// a reload.
    worker_ready: HashSet<String>,
    worker_phase: HashMap<String, WorkerPhase>,
    /// Monotonic id of the last realm of each extension. A callback or call
    /// answer that names an older generation is stale and is ignored.
    generations: HashMap<String, u64>,
    /// Workers that just finished install and activate in this pass, so the
    /// host can persist their version marker only after completion.
    worker_completed: Vec<String>,
    /// When each context last handled a call, message or event.
    last_active: HashMap<String, Instant>,
}

impl RuntimeManager {
    pub fn new() -> Self {
        Self {
            realms: HashMap::new(),
            states: HashMap::new(),
            started_this_session: Vec::new(),
            kinds: HashMap::new(),
            worker_ready: HashSet::new(),
            worker_phase: HashMap::new(),
            generations: HashMap::new(),
            worker_completed: Vec::new(),
            last_active: HashMap::new(),
        }
    }

    /// Marks a service worker's install and activate events as already done, so
    /// a browser restart does not fire them again.
    pub fn mark_worker_ready(&mut self, id: &str) {
        self.kinds.insert(id.to_string(), BackgroundKind::ServiceWorker);
        self.worker_ready.insert(id.to_string());
        self.worker_phase.insert(id.to_string(), WorkerPhase::Running);
    }

    /// The generation of the current or last realm of one extension.
    pub fn generation(&self, id: &str) -> u64 {
        self.generations.get(id).copied().unwrap_or(0)
    }

    /// Workers whose lifecycle reached `Running` since the last call. The host
    /// persists their installed version only now.
    pub fn take_completed_workers(&mut self) -> Vec<String> {
        std::mem::take(&mut self.worker_completed)
    }

    /// Forgets the lifecycle state of one extension, so a reload or an update
    /// runs install and activate again.
    pub fn forget(&mut self, id: &str) {
        self.worker_ready.remove(id);
        self.worker_phase.remove(id);
        self.kinds.remove(id);
        self.last_active.remove(id);
        self.stop(id);
    }

    pub fn is_running_service_worker(&self, id: &str) -> bool {
        self.kinds.get(id) == Some(&BackgroundKind::ServiceWorker) && self.is_running(id)
    }

    pub fn has_running_service_workers(&self) -> bool {
        self.realms
            .keys()
            .any(|id| self.is_running_service_worker(id))
    }

    fn touch(&mut self, id: &str) {
        self.last_active.insert(id.to_string(), Instant::now());
    }

    /// Stops service workers that have been idle for at least `idle_for`.
    ///
    /// A worker with supported work still open is not idle: a pending
    /// `waitUntil` promise, a queued call or an unanswered browser-call
    /// resolver keeps it alive. An install or activate that has not reached
    /// `Running` is never stopped here.
    pub fn stop_idle_workers(&mut self, idle_for: Duration) -> Vec<String> {
        let now = Instant::now();
        let ids: Vec<String> = self
            .realms
            .keys()
            .filter(|id| {
                self.is_running_service_worker(id)
                    && self.worker_phase.get(*id) == Some(&WorkerPhase::Running)
                    && self
                        .last_active
                        .get(*id)
                        .is_none_or(|active| idle_for.is_zero() || now.duration_since(*active) >= idle_for)
            })
            .cloned()
            .collect();
        let mut stopped = Vec::new();
        for id in ids {
            if self.worker_is_busy(&id) {
                continue;
            }
            self.stop(&id);
            stopped.push(id);
        }
        stopped
    }

    /// True when the worker still has supported asynchronous work open.
    fn worker_is_busy(&mut self, id: &str) -> bool {
        let Some(realm) = self.realms.get_mut(id) else {
            return false;
        };
        match realm.evaluate("__foxium_worker_busy()") {
            Ok(text) => text.trim().parse::<u64>().map(|open| open > 0).unwrap_or(false),
            Err(_) => false,
        }
    }

    /// Starts one extension's background context.
    ///
    /// A context that is already running is stopped first, so a reload gets a
    /// clean global. Each script runs once; a second start would register every
    /// listener twice.
    pub fn start(&mut self, plan: &BackgroundPlan) -> Result<(), String> {
        if plan.scripts.is_empty() {
            self.states.insert(plan.id.clone(), State::Stopped);
            return Ok(());
        }
        if !crate::extensions::realm::is_started() {
            crate::extensions::realm::start()?;
        }
        self.kinds.insert(plan.id.clone(), plan.kind);
        self.states.insert(plan.id.clone(), State::Starting);
        let result = self.start_inner(plan);
        match &result {
            Ok(()) => {
                self.states.insert(plan.id.clone(), State::Running);
            }
            Err(problem) => {
                self.fail(&plan.id, problem);
            }
        }
        result
    }

    /// Drops the realm and phase of a context that failed, and keeps the
    /// failure reason for the manager. A later start makes a fresh realm and a
    /// new generation.
    fn fail(&mut self, id: &str, problem: &str) {
        self.realms.remove(id);
        self.worker_phase.remove(id);
        self.last_active.remove(id);
        self.states
            .insert(id.to_string(), State::Failed(problem.to_string()));
    }

    fn start_inner(&mut self, plan: &BackgroundPlan) -> Result<(), String> {
        let generation = self.generation(&plan.id) + 1;
        self.generations.insert(plan.id.clone(), generation);
        self.stop(&plan.id);
        let mut realm = Realm::new(&plan.id)?;
        realm.load("prelude", &prelude(&plan.id, &plan.permissions, &plan.manifest, &plan.scheme))?;
        if plan.kind == BackgroundKind::ServiceWorker {
            realm.load("worker-prelude", WORKER_PRELUDE)?;
        }
        for script in &plan.scripts {
            realm.load(&script.name, &script.code)?;
        }
        // The calls a script makes while it loads (a `storage.local.get` at the
        // top level, an `onStartup` listener) are answered once it has run.
        self.realms.insert(plan.id.clone(), realm);
        if plan.kind == BackgroundKind::ServiceWorker && !self.worker_ready.contains(&plan.id) {
            self.worker_phase
                .insert(plan.id.clone(), WorkerPhase::Installing);
            self.run_worker_event(&plan.id, "install")?;
            self.advance_worker_lifecycle(&plan.id)?;
        } else if plan.kind == BackgroundKind::ServiceWorker {
            self.worker_phase
                .insert(plan.id.clone(), WorkerPhase::Running);
        }
        self.touch(&plan.id);
        Ok(())
    }

    fn run_worker_event(&mut self, id: &str, event: &str) -> Result<(), String> {
        let Some(realm) = self.realms.get_mut(id) else {
            return Ok(());
        };
        realm.run(&format!("__foxium_worker_event({})", json_text(event)))
    }

    /// Moves a service worker from install to activate to running once each
    /// event's `waitUntil` promises settle. Called after every answer, so an
    /// install that awaits `storage` finishes when the browser answers it.
    fn advance_worker_lifecycle(&mut self, id: &str) -> Result<(), String> {
        loop {
            if self.kinds.get(id) != Some(&BackgroundKind::ServiceWorker)
                || self.worker_ready.contains(id)
                || !self.realms.contains_key(id)
            {
                return Ok(());
            }
            let failure = {
                let Some(realm) = self.realms.get_mut(id) else {
                    return Ok(());
                };
                let text = realm.evaluate("__foxium_worker_failure()")?;
                serde_json::from_str::<String>(&text).unwrap_or_default()
            };
            if !failure.is_empty() {
                return Err(failure);
            }
            let pending = {
                let Some(realm) = self.realms.get_mut(id) else {
                    return Ok(());
                };
                let text = realm.evaluate("__foxium_worker_pending()")?;
                text.trim().parse::<i64>().unwrap_or(0)
            };
            if pending > 0 {
                return Ok(());
            }
            match self.worker_phase.get(id).copied() {
                Some(WorkerPhase::Installing) => {
                    self.worker_phase
                        .insert(id.to_string(), WorkerPhase::Activating);
                    self.run_worker_event(id, "activate")?;
                }
                Some(WorkerPhase::Activating) => {
                    self.worker_ready.insert(id.to_string());
                    self.worker_phase
                        .insert(id.to_string(), WorkerPhase::Running);
                    self.worker_completed.push(id.to_string());
                    return Ok(());
                }
                _ => return Ok(()),
            }
        }
    }

    /// Stops one extension's context. The realm is dropped, so its global, its
    /// listeners and its state go with it.
    pub fn stop(&mut self, id: &str) {
        if let Some(realm) = self.realms.remove(id) {
            self.states.insert(id.to_string(), State::Stopping);
            drop(realm);
        }
        self.worker_phase.remove(id);
        self.last_active.remove(id);
        self.states.insert(id.to_string(), State::Stopped);
    }

    /// Stops every context. The engine itself is left running: it belongs to the
    /// process, and shutting it down here would end the contexts of the next
    /// extension to start.
    pub fn stop_all(&mut self) {
        let ids: Vec<String> = self.realms.keys().cloned().collect();
        for id in ids {
            self.stop(&id);
        }
    }

    pub fn is_running(&self, id: &str) -> bool {
        self.realms.contains_key(id) && self.states.get(id) == Some(&State::Running)
    }

    pub fn state(&self, id: &str) -> State {
        self.states.get(id).cloned().unwrap_or(State::Stopped)
    }

    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.realms.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Says whether this extension ran `runtime.onStartup` already.
    pub fn mark_session_started(&mut self, id: &str) -> bool {
        if self.started_this_session.iter().any(|done| done == id) {
            return false;
        }
        self.started_this_session.push(id.to_string());
        true
    }

    /// The calls a context is waiting on, and then runs their answers later.
    ///
    /// A call handed to the browser carries `g<generation>:<id>`, so an answer
    /// that arrives after the realm was replaced cannot settle the new worker.
    pub fn drain(&mut self, id: &str) -> Result<Vec<Call>, String> {
        if !self.realms.contains_key(id) {
            return Ok(Vec::new());
        }
        let generation = self.generation(id);
        let Some(realm) = self.realms.get_mut(id) else {
            return Ok(Vec::new());
        };
        let text = realm.evaluate("__foxium_drain()")?;
        let text: String = serde_json::from_str(&text).unwrap_or_default();
        if text.is_empty() || text == "[]" {
            return Ok(Vec::new());
        }
        let calls: Vec<Value> = serde_json::from_str(&text).map_err(|error| {
            format!("the context answered calls in an unreadable form: {error}")
        })?;
        // An empty pass over the context is the browser checking, not the
        // worker doing work; it must not keep an idle worker alive.
        if !calls.is_empty() {
            self.touch(id);
        }
        let mut out = Vec::with_capacity(calls.len());
        let mut unsafe_answers: Vec<(String, String)> = Vec::new();
        for call in calls {
            let Some(api) = call.get("api").and_then(Value::as_str) else {
                continue;
            };
            let raw_id = call
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let request_id = format!("g{generation}:{raw_id}");
            // The browser answers these. A name it does not know is answered
            // with an error, so the promise of the context settles; a silent
            // drop would leave it pending for ever.
            if api.len() > 64 || !is_background_api(api) {
                unsafe_answers.push((request_id, api.to_string()));
                continue;
            }
            out.push(Call {
                request_id,
                api: api.to_string(),
                args: call.get("args").cloned().unwrap_or(Value::Null),
            });
        }
        for (request_id, api) in unsafe_answers {
            let message = format!("Foxium does not offer {api} to a background context");
            self.answer(id, &request_id, false, &json!({ "message": message }))?;
        }
        Ok(out)
    }

    /// Answers one call of a context. An answer that carries the generation of
    /// an older realm is ignored, so a stale callback cannot resolve or reject
    /// a promise of the new worker.
    pub fn answer(
        &mut self,
        id: &str,
        request_id: &str,
        ok: bool,
        value: &Value,
    ) -> Result<(), String> {
        if !self.realms.contains_key(id) {
            return Ok(());
        }
        let Some((tag, raw_id)) = request_id.split_once(':') else {
            return Ok(());
        };
        let Ok(generation) = tag.strip_prefix('g').unwrap_or(tag).parse::<u64>() else {
            return Ok(());
        };
        if generation != self.generation(id) {
            return Ok(());
        }
        self.touch(id);
        {
            let Some(realm) = self.realms.get_mut(id) else {
                return Ok(());
            };
            let json = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
            let script = format!(
                "__foxium_answer({}, {}, {})",
                json_text(raw_id),
                if ok { "true" } else { "false" },
                json_text(&json)
            );
            realm.run(&script)?;
        }
        if let Err(problem) = self.advance_worker_lifecycle(id) {
            self.fail(id, &problem);
            return Err(problem);
        }
        Ok(())
    }

    /// Delivers one message to the `runtime.onMessage` listeners of a context.
    ///
    /// `envelope` is `{"message": …, "sender": {…}}`. The answer is the JSON text
    /// of the first listener that returned a value, or `None` when no listener
    /// answered.
    pub fn deliver_message(&mut self, id: &str, envelope: &Value) -> Result<Option<String>, String> {
        if !self.realms.contains_key(id) {
            return Err(format!("the extension {id} has no running context"));
        }
        self.touch(id);
        let answer = {
            let Some(realm) = self.realms.get_mut(id) else {
                return Err(format!("the extension {id} has no running context"));
            };
            let text = serde_json::to_string(envelope).unwrap_or_else(|_| "{}".to_string());
            // The listeners run first. The answer is read afterwards, so a
            // listener that answers from a promise reaction has answered.
            realm.call_text("__foxium_receive", &text)?;
            realm.call_text("__foxium_receive_answer", "")?
        };
        if let Err(problem) = self.advance_worker_lifecycle(id) {
            self.fail(id, &problem);
            return Err(problem);
        }
        match answer {
            Some(text) if !text.is_empty() => Ok(Some(text)),
            _ => Ok(None),
        }
    }

    /// Sends a browser event to the listeners of a context.
    pub fn deliver_event(&mut self, id: &str, event: &str, payload: &Value) -> Result<(), String> {
        if !self.realms.contains_key(id) {
            return Err(format!("the extension {id} has no running context"));
        }
        self.touch(id);
        {
            let Some(realm) = self.realms.get_mut(id) else {
                return Err(format!("the extension {id} has no running context"));
            };
            let text = serde_json::to_string(payload).unwrap_or_else(|_| "null".to_string());
            let quoted_event = json_text(event);
            let quoted_payload = json_text(&text);
            realm.run(&format!(
                "__foxium_event({quoted_event}, {quoted_payload})"
            ))?;
        }
        if let Err(problem) = self.advance_worker_lifecycle(id) {
            self.fail(id, &problem);
            return Err(problem);
        }
        Ok(())
    }

    /// The APIs a background context may call. The browser answers them; the
    /// prelude cannot add to the list.
    pub fn api_is_known(api: &str) -> bool {
        is_background_api(api)
    }
}

impl Default for RuntimeManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether `api` is a call the browser answers for a background context.
///
/// A name outside this list never reaches the browser: [`RuntimeManager::drain`]
/// answers it with an error, so a promise of the context settles instead of
/// waiting for ever. The list is a gate, not a description: `permissions.*` was
/// added in G6.5 for the same reason `storage.*` was there in G6.4.
pub fn is_background_api(api: &str) -> bool {
    matches!(
        api,
        "storage.local.get"
            | "storage.local.set"
            | "storage.local.remove"
            | "storage.local.clear"
            | "storage.sync.get"
            | "storage.sync.set"
            | "storage.sync.remove"
            | "storage.sync.clear"
            | "permissions.contains"
            | "permissions.getAll"
            | "permissions.request"
            | "permissions.remove"
            | "runtime.sendMessage"
            | "tabs.sendMessage"
            | "tabs.query"
            | "tabs.get"
            | "tabs.getCurrent"
            | "tabs.create"
            | "tabs.update"
            | "tabs.remove"
            | "tabs.reload"
            | "tabs.executeScript"
            | "tabs.insertCSS"
            | "tabs.removeCSS"
            | "windows.getAll"
            | "windows.getCurrent"
            | "windows.get"
            | "windows.update"
            | "windows.create"
            | "windows.remove"
            | "scripting.executeScript"
            | "scripting.insertCSS"
            | "scripting.removeCSS"
            | "notifications.create"
            | "notifications.clear"
            | "notifications.getAll"
            | "action.setBadgeText"
            | "action.setBadgeBackgroundColor"
            | "action.setTitle"
            | "action.getTitle"
            | "action.setIcon"
            | "action.openPopup"
            | "action.enable"
            | "action.disable"
            | "pageAction.show"
            | "pageAction.hide"
            | "pageAction.isShown"
            | "pageAction.getTitle"
            | "pageAction.setTitle"
            | "pageAction.setIcon"
            | "contextMenus.create"
            | "contextMenus.update"
            | "contextMenus.remove"
            | "contextMenus.removeAll"
            | "alarms.create"
            | "alarms.get"
            | "alarms.getAll"
            | "alarms.clear"
            | "alarms.clearAll"
            | "scripting.registerContentScripts"
            | "scripting.getRegisteredContentScripts"
            | "scripting.unregisterContentScripts"
            | "scripting.updateContentScripts"
            | "declarativeNetRequest.updateDynamicRules"
            | "declarativeNetRequest.getDynamicRules"
            | "declarativeNetRequest.updateSessionRules"
            | "declarativeNetRequest.getSessionRules"
            | "declarativeNetRequest.getEnabledRulesets"
            | "declarativeNetRequest.updateEnabledRulesets"
            | "declarativeNetRequest.isRegexSupported"
            | "tabs.duplicate"
            | "tabs.move"
            | "history.search"
            | "history.addUrl"
            | "history.deleteUrl"
            | "history.deleteAll"
            | "bookmarks.search"
            | "bookmarks.get"
            | "bookmarks.getTree"
            | "bookmarks.create"
            | "bookmarks.remove"
            | "bookmarks.update"
            | "downloads.download"
            | "downloads.search"
            | "downloads.cancel"
            | "downloads.erase"
            | "console.log"
            | "console.warn"
            | "console.error"
    )
}

/// JSON text of a string, safe inside a script: the line separators that JSON
/// allows but a script literal does not are escaped.
fn json_text(text: &str) -> String {
    serde_json::to_string(text)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Reads the background scripts a manifest names.
///
/// `directory` is the installed copy of the extension. A path that leaves the
/// directory, a file that is too big and a file that does not exist are all
/// refused, so a manifest cannot read the rest of the disk.
pub fn read_background(
    directory: &Path,
    entry: &crate::extensions::manifest::Background,
) -> Result<Vec<BackgroundScript>, String> {
    let mut names: Vec<String> = entry.scripts.clone();
    if let Some(page) = &entry.page {
        names.push(page.clone());
    }
    if names.len() > MAX_BACKGROUND_SCRIPTS {
        return Err(format!(
            "the manifest names more than {MAX_BACKGROUND_SCRIPTS} background scripts"
        ));
    }
    let mut scripts = Vec::new();
    let mut budget = MAX_BACKGROUND_BYTES;
    for name in names {
        let relative = Path::new(&name);
        if relative.is_absolute()
            || relative
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(format!("the background path {name} is not inside the extension"));
        }
        let path = directory.join(relative);
        let Ok(metadata) = std::fs::metadata(&path) else {
            return Err(format!("the background file {name} does not exist"));
        };
        if !metadata.is_file() {
            return Err(format!("the background path {name} is not a file"));
        }
        let size = metadata.len() as usize;
        if size > budget {
            return Err("the background scripts are larger than 1 MB".to_string());
        }
        budget -= size;
        let code = std::fs::read_to_string(&path)
            .map_err(|error| format!("the background file {name} cannot be read: {error}"))?;
        scripts.push(BackgroundScript { name, code });
    }
    Ok(scripts)
}

/// Reads the Manifest V3 service worker a manifest names.
pub fn read_service_worker(
    directory: &Path,
    name: &str,
) -> Result<Vec<BackgroundScript>, String> {
    let relative = Path::new(name);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(format!("the service worker path {name} is not inside the extension"));
    }
    let path = directory.join(relative);
    let Ok(metadata) = std::fs::metadata(&path) else {
        return Err(format!("the service worker file {name} does not exist"));
    };
    if !metadata.is_file() {
        return Err(format!("the service worker path {name} is not a file"));
    }
    if metadata.len() as usize > MAX_BACKGROUND_BYTES {
        return Err("the service worker is larger than 1 MB".to_string());
    }
    let code = std::fs::read_to_string(&path)
        .map_err(|error| format!("the service worker file {name} cannot be read: {error}"))?;
    Ok(vec![BackgroundScript {
        name: name.to_string(),
        code,
    }])
}

/// The `chrome.*` and `browser.*` prelude of a background context.
///
/// Everything privileged is a queued call: the prelude records it, Rust reads it
/// with `__foxium_drain`, performs it with the permissions of the manifest and
/// answers with `__foxium_answer`. The context itself has no way to reach the
/// disk, the network or another extension.
pub fn prelude(id: &str, permissions: &[String], manifest: &str, scheme: &str) -> String {
    PRELUDE
        .replace("@ID@", &json_text(id))
        .replace("@PERMISSIONS@", &{
            let list = serde_json::to_string(permissions).unwrap_or_else(|_| "[]".to_string());
            list
        })
        .replace("@MANIFEST@", manifest)
        .replace("@SCHEME@", scheme)
}

const PRELUDE: &str = r#"
var __foxiumId = @ID@;
var __foxiumPermissions = @PERMISSIONS@;
var __foxiumManifest = @MANIFEST@;
var __foxiumQueue = [];
var __foxiumResolvers = {};
var __foxiumListeners = [];
var __foxiumEvents = {};
var __foxiumNext = 0;
var __foxiumLastError = null;

function __foxiumJson(value) {
  if (value === undefined) { return 'null'; }
  var text = JSON.stringify(value);
  return (typeof text === 'string') ? text : 'null';
}

function __foxiumCall(api, args) {
  var id = 'r' + (++__foxiumNext);
  __foxiumQueue.push({ id: id, api: api, args: args });
  return id;
}

/* A call that answers later. With a callback it answers the Chrome way and
   reports `runtime.lastError`; without one it answers a Promise. */
function __foxiumAsk(api, args, callback) {
  if (typeof callback !== 'function') {
    callback = null;
  }
  if (callback === null) {
    return new Promise(function (resolve, reject) {
      var id = __foxiumCall(api, args);
      __foxiumResolvers[id] = { resolve: resolve, reject: reject };
    });
  }
  var id = __foxiumCall(api, args);
  __foxiumResolvers[id] = { callback: callback };
  return undefined;
}

function __foxium_drain() {
  var calls = __foxiumQueue;
  __foxiumQueue = [];
  return __foxiumJson(calls);
}

function __foxium_answer(requestId, ok, json) {
  var entry = __foxiumResolvers[requestId];
  if (!entry) { return; }
  delete __foxiumResolvers[requestId];
  var value;
  try { value = JSON.parse(json); } catch (error) { value = undefined; }
  if (ok) {
    if (entry.callback) {
      __foxiumLastError = null;
      try { entry.callback(value); } catch (error) {}
    } else if (entry.resolve) {
      entry.resolve(value);
    }
    return;
  }
  var message = (value && value.message) ? String(value.message) : 'the call failed';
  if (entry.callback) {
    __foxiumLastError = { message: message };
    try { entry.callback(undefined); } catch (error) {}
    __foxiumLastError = null;
  } else if (entry.reject) {
    entry.reject(new Error(message));
  }
}

function __foxiumOn(name, listener) {
  if (typeof listener !== 'function') { return; }
  if (!__foxiumEvents[name]) { __foxiumEvents[name] = []; }
  var list = __foxiumEvents[name];
  for (var i = 0; i < list.length; i++) {
    if (list[i] === listener) { return; }
  }
  list.push(listener);
}

function __foxiumOff(name, listener) {
  var list = __foxiumEvents[name];
  if (!list) { return; }
  for (var i = 0; i < list.length; i++) {
    if (list[i] === listener) { list.splice(i, 1); return; }
  }
}

function __foxiumHas(name, listener) {
  var list = __foxiumEvents[name];
  if (!list) { return false; }
  for (var i = 0; i < list.length; i++) {
    if (list[i] === listener) { return true; }
  }
  return false;
}

/* G8 Update 3: a Manifest V3 service worker's install/activate events. The
   handlers get an event object with `waitUntil`; the browser reads how many
   promises are still open before it moves to activate and to running. */
var __foxiumWorkerPending = [];
var __foxiumWorkerFailure = null;

function __foxiumWorkerFail(message) {
  if (!__foxiumWorkerFailure) {
    __foxiumWorkerFailure = String(message || 'the service worker failed');
  }
}

function __foxiumWorkerTrack(promise) {
  if (!promise || typeof promise.then !== 'function') { return; }
  var entry = { done: false };
  __foxiumWorkerPending.push(entry);
  try {
    promise.then(function () { entry.done = true; }, function (error) {
      entry.done = true;
      __foxiumWorkerFail((error && error.message) ? error.message : String(error));
    });
  } catch (error) {
    entry.done = true;
    __foxiumWorkerFail((error && error.message) ? error.message : String(error));
  }
}

function __foxium_worker_event(type) {
  __foxiumWorkerFailure = null;
  var event = {
    type: String(type),
    waitUntil: function (promise) { __foxiumWorkerTrack(promise); }
  };
  var list = __foxiumEvents['worker:' + String(type)] || [];
  for (var i = 0; i < list.length; i++) {
    try {
      var result = list[i](event);
      __foxiumWorkerTrack(result);
    } catch (error) {
      __foxiumLastError = { message: String(error) };
      __foxiumWorkerFail((error && error.message) ? error.message : String(error));
    }
  }
  return '';
}

function __foxium_worker_pending() {
  var open = 0;
  for (var i = 0; i < __foxiumWorkerPending.length; i++) {
    if (!__foxiumWorkerPending[i].done) { open++; }
  }
  return open;
}

function __foxium_worker_failure() {
  return __foxiumWorkerFailure || '';
}

/* Supported work still open: lifecycle promises, queued calls or calls the
   browser has not answered yet. The idle check must not stop the worker. */
function __foxium_worker_busy() {
  var open = 0;
  for (var i = 0; i < __foxiumWorkerPending.length; i++) {
    if (!__foxiumWorkerPending[i].done) { open++; }
  }
  for (var key in __foxiumResolvers) {
    if (Object.prototype.hasOwnProperty.call(__foxiumResolvers, key)) { open++; }
  }
  open += __foxiumQueue.length;
  return open;
}

/* One event object with the three methods Chrome and Firefox define. */
function __foxiumEvent(name) {
  return {
    addListener: function (listener) { __foxiumOn(name, listener); },
    removeListener: function (listener) { __foxiumOff(name, listener); },
    hasListener: function (listener) { return __foxiumHas(name, listener); },
    hasListeners: function () { return (__foxiumEvents[name] || []).length > 0; }
  };
}

/* `storage.local` and `storage.sync` differ only in the name of the call. They
   share one store in this build. */
function __foxiumArea(prefix) {
  return {
    get: function (keys, callback) {
      if (typeof keys === 'function') { callback = keys; keys = null; }
      return __foxiumAsk(prefix + '.get', [keys === undefined ? null : keys], callback);
    },
    set: function (items, callback) {
      return __foxiumAsk(prefix + '.set', [items === undefined ? null : items], callback);
    },
    remove: function (keys, callback) {
      return __foxiumAsk(prefix + '.remove', [keys === undefined ? null : keys], callback);
    },
    clear: function (callback) {
      return __foxiumAsk(prefix + '.clear', [], callback);
    }
  };
}

/* `runtime.lastError` is only set while a callback runs, as in Chrome. A getter
   reads the value of that moment; a stored null would always be stale. */
function __foxiumLastErrorOn(target) {
  if (!target) { return; }
  try {
    Object.defineProperty(target, 'lastError', {
      get: function () { return __foxiumLastError; },
      configurable: true
    });
  } catch (error) {}
}

function __foxiumFire(name, payload) {
  var list = __foxiumEvents[name];
  if (!list) { return; }
  for (var i = 0; i < list.length; i++) {
    try { list[i](payload); } catch (error) {
      __foxiumLastError = { message: String(error) };
    }
  }
}

function __foxium_event(name, text) {
  var payload;
  try { payload = JSON.parse(text); } catch (error) { payload = undefined; }
  // A tab event does not hand its listener one object, as Chrome and Firefox
  // define them: `onUpdated` gets (tabId, changeInfo), `onRemoved` gets
  // (tabId, removeInfo).
  if (name === 'tabs.onUpdated' || name === 'tabs.onRemoved') {
    var tabList = __foxiumEvents[name];
    if (!tabList || !payload) { return; }
    for (var t = 0; t < tabList.length; t++) {
      try {
        if (name === 'tabs.onUpdated') {
          tabList[t](payload.tabId, payload.changeInfo || {});
        } else {
          tabList[t](payload.tabId, payload);
        }
      } catch (error) {
        __foxiumLastError = { message: String(error) };
      }
    }
    return;
  }
  if (name === 'commands.onCommand') {
    var commandList = __foxiumEvents[name];
    if (!commandList || !payload) { return; }
    for (var c = 0; c < commandList.length; c++) {
      try {
        commandList[c](payload.command, payload.tab);
      } catch (error) {
        __foxiumLastError = { message: String(error) };
      }
    }
    return;
  }
  if (name === 'storage.onChanged') {
    var list = __foxiumEvents[name];
    if (!list) { return; }
    for (var i = 0; i < list.length; i++) {
      try { list[i](payload.changes, payload.area); } catch (error) {
        __foxiumLastError = { message: String(error) };
      }
    }
    return;
  }
  __foxiumFire(name, payload);
}

/* One message from the browser or from a content script. A listener answers by
   returning a value (or by calling sendResponse at once). The answer is the JSON
   text of the first value, so Rust can send it back to the sender. */
/* The answer of the last message. A listener may answer from a promise
   reaction, so the browser reads it in a second call, after the jobs ran. */
var __foxiumPending = null;

function __foxium_receive(text) {
  var envelope;
  try { envelope = JSON.parse(text); } catch (error) { return ''; }
  var message = envelope.message;
  var sender = envelope.sender || {};
  var pending = { answered: false, answer: undefined };
  __foxiumPending = pending;
  function sendResponse(value) {
    if (pending.answered) { return; }
    pending.answered = true;
    pending.answer = value;
  }
  for (var i = 0; i < __foxiumListeners.length; i++) {
    try {
      var result = __foxiumListeners[i](message, sender, sendResponse);
      // `true` keeps the channel open for a later `sendResponse`, as in Chrome;
      // it is not an answer of its own.
      if (result !== undefined && result !== true && !pending.answered) {
        pending.answered = true;
        pending.answer = result;
      }
    } catch (error) {
      __foxiumLastError = { message: String(error) };
    }
  }
  return '';
}

function __foxium_receive_answer() {
  var pending = __foxiumPending;
  __foxiumPending = null;
  if (!pending || !pending.answered) { return ''; }
  return __foxiumJson(pending.answer);
}

/* There is no page console here, so the lines go to the browser process. */
function __foxiumConsole(level, args) {
  var parts = [];
  for (var i = 0; i < args.length; i++) {
    var value = args[i];
    if (typeof value === 'string') { parts.push(value); continue; }
    try { parts.push(JSON.stringify(value)); } catch (error) { parts.push(String(value)); }
  }
  __foxiumCall('console.' + level, [parts.join(' ')]);
}

var console = {
  log: function () { __foxiumConsole('log', arguments); },
  info: function () { __foxiumConsole('log', arguments); },
  warn: function () { __foxiumConsole('warn', arguments); },
  error: function () { __foxiumConsole('error', arguments); }
};

var chrome = {
  runtime: {
    id: __foxiumId,
    getManifest: function () { return __foxiumManifest; },
    getURL: function (path) { return '@SCHEME@://' + __foxiumId + '/' + String(path || ''); },
    sendMessage: function (message, callback) {
      return __foxiumAsk('runtime.sendMessage', [message], callback);
    },
    onMessage: {
      addListener: function (listener) {
        if (typeof listener !== 'function') { return; }
        for (var i = 0; i < __foxiumListeners.length; i++) {
          if (__foxiumListeners[i] === listener) { return; }
        }
        __foxiumListeners.push(listener);
      },
      removeListener: function (listener) {
        for (var i = 0; i < __foxiumListeners.length; i++) {
          if (__foxiumListeners[i] === listener) { __foxiumListeners.splice(i, 1); return; }
        }
      },
      hasListener: function (listener) {
        for (var i = 0; i < __foxiumListeners.length; i++) {
          if (__foxiumListeners[i] === listener) { return true; }
        }
        return false;
      }
    },
    OnInstalledReason: {
      INSTALL: 'install',
      UPDATE: 'update',
      CHROME_UPDATE: 'chrome_update',
      SHARED_MODULE_UPDATE: 'shared_module_update'
    },
    onInstalled: __foxiumEvent('runtime.onInstalled'),
    onStartup: __foxiumEvent('runtime.onStartup')
  },
  tabs: {
    sendMessage: function (tabId, message, callback) {
      if (typeof message === 'function') { callback = message; message = undefined; }
      return __foxiumAsk('tabs.sendMessage', [tabId, message], callback);
    },
    query: function (queryInfo, callback) {
      return __foxiumAsk('tabs.query', [queryInfo || {}], callback);
    },
    get: function (tabId, callback) {
      return __foxiumAsk('tabs.get', [tabId], callback);
    },
    getCurrent: function (callback) {
      return __foxiumAsk('tabs.getCurrent', [], callback);
    },
    create: function (properties, callback) {
      return __foxiumAsk('tabs.create', [properties || {}], callback);
    },
    update: function (tabId, properties, callback) {
      return __foxiumAsk('tabs.update', [tabId, properties || {}], callback);
    },
    remove: function (tabIds, callback) {
      return __foxiumAsk('tabs.remove', [tabIds], callback);
    },
    reload: function (tabId, callback) {
      if (typeof tabId === 'function') { callback = tabId; tabId = undefined; }
      return __foxiumAsk('tabs.reload', [tabId], callback);
    },
    executeScript: function (tabId, details, callback) {
      if (typeof details === 'function') { callback = details; details = tabId; tabId = undefined; }
      return __foxiumAsk('tabs.executeScript', [tabId, details || {}], callback);
    },
    insertCSS: function (tabId, details, callback) {
      if (typeof details === 'function') { callback = details; details = tabId; tabId = undefined; }
      return __foxiumAsk('tabs.insertCSS', [tabId, details || {}], callback);
    },
    removeCSS: function (tabId, details, callback) {
      if (typeof details === 'function') { callback = details; details = tabId; tabId = undefined; }
      return __foxiumAsk('tabs.removeCSS', [tabId, details || {}], callback);
    },
    /* G6.5: the browser sends these from the real tab model. */
    onCreated: __foxiumEvent('tabs.onCreated'),
    onUpdated: __foxiumEvent('tabs.onUpdated'),
    onRemoved: __foxiumEvent('tabs.onRemoved'),
    onActivated: __foxiumEvent('tabs.onActivated')
  },
  storage: {
    local: __foxiumArea('storage.local'),
    sync: __foxiumArea('storage.sync'),
    onChanged: __foxiumEvent('storage.onChanged')
  },
  /* G6.5: reporting and asking about grants needs no permission in Chrome or
     Firefox. A request is answered by the user, never by the browser alone. */
  permissions: {
    contains: function (request, callback) {
      return __foxiumAsk('permissions.contains', [request || {}], callback);
    },
    getAll: function (callback) {
      return __foxiumAsk('permissions.getAll', [], callback);
    },
    request: function (request, callback) {
      return __foxiumAsk('permissions.request', [request || {}], callback);
    },
    remove: function (request, callback) {
      return __foxiumAsk('permissions.remove', [request || {}], callback);
    },
    onAdded: __foxiumEvent('permissions.onAdded'),
    onRemoved: __foxiumEvent('permissions.onRemoved')
  },
  /* G7: the browser services. Each one is answered by the browser process from
     its own tab model, stores and engine; nothing is simulated here. */
  windows: {
    getAll: function (query, callback) {
      return __foxiumAsk('windows.getAll', [query || {}], callback);
    },
    getCurrent: function (query, callback) {
      return __foxiumAsk('windows.getCurrent', [query || {}], callback);
    },
    get: function (id, callback) {
      return __foxiumAsk('windows.get', [id], callback);
    },
    update: function (id, info, callback) {
      return __foxiumAsk('windows.update', [id, info || {}], callback);
    },
    create: function (info, callback) {
      return __foxiumAsk('windows.create', [info || {}], callback);
    },
    remove: function (id, callback) {
      return __foxiumAsk('windows.remove', [id], callback);
    }
  },
  scripting: {
    executeScript: function (injection, callback) {
      return __foxiumAsk('scripting.executeScript', [injection || {}], callback);
    },
    insertCSS: function (injection, callback) {
      return __foxiumAsk('scripting.insertCSS', [injection || {}], callback);
    },
    removeCSS: function (injection, callback) {
      return __foxiumAsk('scripting.removeCSS', [injection || {}], callback);
    },
    registerContentScripts: function (scripts, callback) {
      return __foxiumAsk('scripting.registerContentScripts', [scripts || []], callback);
    },
    getRegisteredContentScripts: function (filter, callback) {
      if (typeof filter === 'function') { callback = filter; filter = {}; }
      return __foxiumAsk('scripting.getRegisteredContentScripts', [filter || {}], callback);
    },
    unregisterContentScripts: function (filter, callback) {
      if (typeof filter === 'function') { callback = filter; filter = {}; }
      return __foxiumAsk('scripting.unregisterContentScripts', [filter || {}], callback);
    },
    updateContentScripts: function (scripts, callback) {
      return __foxiumAsk('scripting.updateContentScripts', [scripts || []], callback);
    }
  },
  notifications: {
    create: function (idOrOptions, optionsOrCallback, callback) {
      var id = '';
      var options = idOrOptions;
      var cb = callback;
      if (typeof idOrOptions === 'string') {
        id = idOrOptions;
        options = optionsOrCallback;
      } else if (typeof optionsOrCallback === 'function') {
        cb = optionsOrCallback;
      }
      return __foxiumAsk('notifications.create', [id, options || {}], cb);
    },
    clear: function (id, callback) {
      return __foxiumAsk('notifications.clear', [id || ''], callback);
    },
    getAll: function (callback) {
      return __foxiumAsk('notifications.getAll', [], callback);
    },
    onClicked: __foxiumEvent('notifications.onClicked')
  },
  action: {
    setBadgeText: function (details, callback) {
      return __foxiumAsk('action.setBadgeText', [details || {}], callback);
    },
    setTitle: function (details, callback) {
      return __foxiumAsk('action.setTitle', [details || {}], callback);
    },
    getTitle: function (details, callback) {
      return __foxiumAsk('action.getTitle', [details || {}], callback);
    },
    setIcon: function (details, callback) {
      return __foxiumAsk('action.setIcon', [details || {}], callback);
    },
    openPopup: function (callback) {
      return __foxiumAsk('action.openPopup', [], callback);
    },
    /* G7.2: the rest of the action surface. */
    setBadgeBackgroundColor: function (details, callback) {
      return __foxiumAsk('action.setBadgeBackgroundColor', [details || {}], callback);
    },
    setIcon: function (details, callback) {
      return __foxiumAsk('action.setIcon', [details || {}], callback);
    },
    enable: function (tabId, callback) {
      if (typeof tabId === 'function') { callback = tabId; tabId = null; }
      return __foxiumAsk('action.enable', [tabId === undefined ? null : tabId], callback);
    },
    disable: function (tabId, callback) {
      if (typeof tabId === 'function') { callback = tabId; tabId = null; }
      return __foxiumAsk('action.disable', [tabId === undefined ? null : tabId], callback);
    },
    onClicked: __foxiumEvent('action.onClicked')
  },
  /* G7.2: the browser integration services. Each call is answered by the
     browser process, with the extension's permissions and its own state. */
  pageAction: {
    show: function (tabId, callback) {
      return __foxiumAsk('pageAction.show', [tabId], callback);
    },
    hide: function (tabId, callback) {
      return __foxiumAsk('pageAction.hide', [tabId], callback);
    },
    isShown: function (details, callback) {
      if (typeof details === 'function') { callback = details; details = {}; }
      return __foxiumAsk('pageAction.isShown', [(details && details.tabId) || null], callback);
    },
    getTitle: function (details, callback) {
      if (typeof details === 'function') { callback = details; details = {}; }
      return __foxiumAsk('pageAction.getTitle', [details || {}], callback);
    },
    setTitle: function (details, callback) {
      return __foxiumAsk('pageAction.setTitle', [details || {}], callback);
    },
    setIcon: function (details, callback) {
      return __foxiumAsk('pageAction.setIcon', [details || {}], callback);
    },
    onClicked: __foxiumEvent('pageAction.onClicked')
  },
  contextMenus: {
    create: function (properties, callback) {
      return __foxiumAsk('contextMenus.create', [properties || {}], callback);
    },
    update: function (id, properties, callback) {
      return __foxiumAsk('contextMenus.update', [id, properties || {}], callback);
    },
    remove: function (id, callback) {
      return __foxiumAsk('contextMenus.remove', [id], callback);
    },
    removeAll: function (callback) {
      return __foxiumAsk('contextMenus.removeAll', [], callback);
    },
    onClicked: __foxiumEvent('contextMenus.onClicked')
  },
  alarms: {
    create: function (name, info, callback) {
      if (typeof info === 'function') { callback = info; info = {}; }
      return __foxiumAsk('alarms.create', [String(name), info || {}], callback);
    },
    get: function (name, callback) {
      return __foxiumAsk('alarms.get', [String(name)], callback);
    },
    getAll: function (callback) {
      return __foxiumAsk('alarms.getAll', [], callback);
    },
    clear: function (name, callback) {
      return __foxiumAsk('alarms.clear', [String(name)], callback);
    },
    clearAll: function (callback) {
      return __foxiumAsk('alarms.clearAll', [], callback);
    },
    onAlarm: __foxiumEvent('alarms.onAlarm')
  },
  declarativeNetRequest: {
    updateDynamicRules: function (options, callback) {
      return __foxiumAsk('declarativeNetRequest.updateDynamicRules', [options || {}], callback);
    },
    getDynamicRules: function (callback) {
      return __foxiumAsk('declarativeNetRequest.getDynamicRules', [], callback);
    },
    updateSessionRules: function (options, callback) {
      return __foxiumAsk('declarativeNetRequest.updateSessionRules', [options || {}], callback);
    },
    getSessionRules: function (callback) {
      return __foxiumAsk('declarativeNetRequest.getSessionRules', [], callback);
    },
    getEnabledRulesets: function (callback) {
      return __foxiumAsk('declarativeNetRequest.getEnabledRulesets', [], callback);
    },
    updateEnabledRulesets: function (options, callback) {
      return __foxiumAsk('declarativeNetRequest.updateEnabledRulesets', [options || {}], callback);
    },
    isRegexSupported: function (options, callback) {
      return __foxiumAsk('declarativeNetRequest.isRegexSupported', [options || {}], callback);
    }
  },
  commands: {
    onCommand: __foxiumEvent('commands.onCommand')
  },
  webRequest: {
    onBeforeRequest: __foxiumEvent('webRequest.onBeforeRequest'),
    onBeforeRedirect: __foxiumEvent('webRequest.onBeforeRedirect'),
    onCompleted: __foxiumEvent('webRequest.onCompleted'),
    onErrorOccurred: __foxiumEvent('webRequest.onErrorOccurred')
  },
  history: {
    search: function (query, callback) {
      return __foxiumAsk('history.search', [query || {}], callback);
    },
    addUrl: function (details, callback) {
      return __foxiumAsk('history.addUrl', [details || {}], callback);
    },
    deleteUrl: function (details, callback) {
      return __foxiumAsk('history.deleteUrl', [details || {}], callback);
    },
    deleteAll: function (callback) {
      return __foxiumAsk('history.deleteAll', [], callback);
    }
  },
  bookmarks: {
    search: function (query, callback) {
      return __foxiumAsk('bookmarks.search', [query], callback);
    },
    get: function (id, callback) {
      return __foxiumAsk('bookmarks.get', [id], callback);
    },
    getTree: function (callback) {
      return __foxiumAsk('bookmarks.getTree', [], callback);
    },
    create: function (bookmark, callback) {
      return __foxiumAsk('bookmarks.create', [bookmark || {}], callback);
    },
    remove: function (id, callback) {
      return __foxiumAsk('bookmarks.remove', [id], callback);
    },
    update: function (id, changes, callback) {
      return __foxiumAsk('bookmarks.update', [id, changes || {}], callback);
    }
  },
  downloads: {
    download: function (options, callback) {
      return __foxiumAsk('downloads.download', [options || {}], callback);
    },
    search: function (query, callback) {
      return __foxiumAsk('downloads.search', [query || {}], callback);
    },
    cancel: function (id, callback) {
      return __foxiumAsk('downloads.cancel', [id], callback);
    },
    erase: function (query, callback) {
      return __foxiumAsk('downloads.erase', [query || {}], callback);
    }
  }
};

/* The Firefox view: the same calls. Every function answers a Promise when it is
   called without a callback, which is what `browser.*` promises. */
var browser = {
  runtime: {
    id: __foxiumId,
    getManifest: chrome.runtime.getManifest,
    getURL: chrome.runtime.getURL,
    sendMessage: chrome.runtime.sendMessage,
    OnInstalledReason: chrome.runtime.OnInstalledReason,
    onMessage: chrome.runtime.onMessage,
    onInstalled: chrome.runtime.onInstalled,
    onStartup: chrome.runtime.onStartup
  },
  tabs: {
    sendMessage: chrome.tabs.sendMessage,
    query: chrome.tabs.query,
    get: chrome.tabs.get,
    getCurrent: chrome.tabs.getCurrent,
    create: chrome.tabs.create,
    update: chrome.tabs.update,
    remove: chrome.tabs.remove,
    reload: chrome.tabs.reload,
    executeScript: chrome.tabs.executeScript,
    insertCSS: chrome.tabs.insertCSS,
    removeCSS: chrome.tabs.removeCSS,
    onCreated: chrome.tabs.onCreated,
    onUpdated: chrome.tabs.onUpdated,
    onRemoved: chrome.tabs.onRemoved,
    onActivated: chrome.tabs.onActivated
  },
  storage: {
    local: chrome.storage.local,
    sync: chrome.storage.sync,
    onChanged: chrome.storage.onChanged
  },
  permissions: {
    contains: chrome.permissions.contains,
    getAll: chrome.permissions.getAll,
    request: chrome.permissions.request,
    remove: chrome.permissions.remove,
    onAdded: chrome.permissions.onAdded,
    onRemoved: chrome.permissions.onRemoved
  },
  windows: chrome.windows,
  scripting: chrome.scripting,
  notifications: chrome.notifications,
  action: chrome.action,
  pageAction: chrome.pageAction,
  contextMenus: chrome.contextMenus,
  alarms: chrome.alarms,
  declarativeNetRequest: chrome.declarativeNetRequest,
  commands: chrome.commands,
  webRequest: chrome.webRequest,
  history: chrome.history,
  bookmarks: chrome.bookmarks,
  downloads: chrome.downloads
};

__foxiumLastErrorOn(chrome.runtime);
__foxiumLastErrorOn(browser.runtime);
"#;

/// The extra globals of a Manifest V3 service worker: `self` is the global,
/// with `addEventListener` for `install` and `activate`, plus the two promises
/// a worker commonly calls while it starts. There is still no DOM.
const WORKER_PRELUDE: &str = r#"
var self = globalThis;

self.addEventListener = function (type, listener) {
  if (typeof listener !== 'function') { return; }
  __foxiumOn('worker:' + String(type), listener);
};

self.removeEventListener = function (type, listener) {
  __foxiumOff('worker:' + String(type), listener);
};

self.skipWaiting = function () { return Promise.resolve(); };

self.clients = {
  claim: function () { return Promise.resolve(); }
};
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(id: &str, code: &str) -> BackgroundPlan {
        BackgroundPlan {
            id: id.to_string(),
            permissions: vec!["storage".to_string()],
            manifest: "{\"name\":\"probe\",\"version\":\"1.0\"}".to_string(),
            scheme: "chrome-extension".to_string(),
            scripts: vec![BackgroundScript {
                name: "background.js".to_string(),
                code: code.to_string(),
            }],
            kind: BackgroundKind::Persistent,
        }
    }

    fn write_worker_manifest(
        directory: &Path,
        name: &str,
        version: &str,
        optional: &[&str],
    ) {
        let optional_list = optional
            .iter()
            .map(|item| format!("\"{item}\""))
            .collect::<Vec<_>>()
            .join(",");
        let text = format!(
            r#"{{"manifest_version":3,"name":"{name}","version":"{version}",
                "permissions":["storage","alarms"],
                "optional_permissions":[{optional_list}],
                "background":{{"service_worker":"worker.js"}}}}"#
        );
        std::fs::write(directory.join("manifest.json"), text).expect("a manifest");
    }

    /// A disposable MV3 service-worker extension for the Update 4 hardening
    /// cases. Returns the manager, its package directory and its profile.
    fn worker_extension(
        tag: &str,
        id: &str,
        version: &str,
        optional: &[&str],
        code: &str,
    ) -> (
        crate::extension_host::Extensions,
        std::path::PathBuf,
        std::rc::Rc<crate::store::Profile>,
    ) {
        let root = std::env::temp_dir().join(format!("foxium-g64-u4-{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        let profile = std::rc::Rc::new(crate::store::Profile::open(&root).expect("a profile"));
        let directory = profile.root().join("extensions").join(id);
        std::fs::create_dir_all(&directory).expect("a directory");
        write_worker_manifest(&directory, tag, version, optional);
        std::fs::write(directory.join("worker.js"), code).expect("a worker script");
        let mut registry = crate::extensions::registry::Registry::default();
        registry
            .insert(crate::extensions::registry::InstalledExtension {
                id: id.to_string(),
                name: tag.to_string(),
                version: version.to_string(),
                description: String::new(),
                source: crate::extensions::registry::InstallSource::Directory,
                directory: directory.to_string_lossy().into_owned(),
                enabled: true,
                permissions: vec!["storage".to_string(), "alarms".to_string()],
                host_permissions: Vec::new(),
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
        let extensions = crate::extension_host::Extensions::new(registry, profile.clone());
        (extensions, directory, profile)
    }

    fn worker_marker(profile: &crate::store::Profile, id: &str) -> std::path::PathBuf {
        profile
            .root()
            .join("extension-workers")
            .join(format!("{id}.txt"))
    }

    /// Answers every queued storage call and returns the calls that need the
    /// browser. The pass count is fixed, so a promise chain of several browser
    /// answers settles without waiting on real time.
    fn settle_calls(
        extensions: &crate::extension_host::Extensions,
        id: &str,
    ) -> Result<Vec<Call>, String> {
        let mut waiting = Vec::new();
        for _ in 0..32 {
            waiting.extend(extensions.background_step(id)?);
        }
        Ok(waiting)
    }

    fn worker_message(
        extensions: &crate::extension_host::Extensions,
        id: &str,
        kind: &str,
    ) -> Result<Option<Value>, String> {
        extensions.deliver_to_background(id, &json!({ "kind": kind }), &json!({}))
    }

    /// A worker that counts lifecycle and work in storage and answers a report
    /// synchronously from its in-memory copy. It survives an idle restart with
    /// the stored counts intact.
    const HARDEN_WORKER: &str = r#"
        var boot = 0;
        boot++;
        var info = { installs: 0, activates: 0, messages: 0, events: 0, last: '', tabResult: 'none' };
        browser.storage.local.get(['installs', 'activates', 'messages', 'events', 'last']).then(function (stored) {
          if (typeof stored.installs === 'number') { info.installs = stored.installs; }
          if (typeof stored.activates === 'number') { info.activates = stored.activates; }
          if (typeof stored.messages === 'number') { info.messages = stored.messages; }
          if (typeof stored.events === 'number') { info.events = stored.events; }
          if (typeof stored.last === 'string') { info.last = stored.last; }
        });
        self.addEventListener('install', function (event) {
          event.waitUntil(browser.storage.local.get(['installs']).then(function (stored) {
            info.installs = (stored.installs || 0) + 1;
            return browser.storage.local.set({ installs: info.installs });
          }));
        });
        self.addEventListener('activate', function (event) {
          event.waitUntil(browser.storage.local.get(['activates']).then(function (stored) {
            info.activates = (stored.activates || 0) + 1;
            return browser.storage.local.set({ activates: info.activates });
          }));
        });
        chrome.runtime.onMessage.addListener(function (message, sender, sendResponse) {
          if (message && message.kind === 'report') {
            sendResponse({
              installs: info.installs, activates: info.activates,
              messages: info.messages, events: info.events, last: info.last,
              boot: boot, tabResult: info.tabResult,
              selfIsGlobal: self === globalThis,
              hasWindow: typeof window !== 'undefined',
              hasDocument: typeof document !== 'undefined'
            });
            return true;
          }
          if (message && message.kind === 'ping') {
            info.messages += 1;
            browser.storage.local.set({ messages: info.messages });
            sendResponse({ n: info.messages, boot: boot });
            return true;
          }
          if (message && message.kind === 'tab') {
            browser.tabs.sendMessage(1, { kind: 'from-worker' }).then(function (reply) {
              info.tabResult = reply;
            }, function (error) {
              info.tabResult = 'error:' + error.message;
            });
            sendResponse({ queued: true, boot: boot });
            return true;
          }
          if (message && message.kind === 'ask') {
            browser.permissions.request({ permissions: ['tabs'] }).then(function (granted) {
              info.tabResult = 'granted:' + granted;
            }, function (error) {
              info.tabResult = 'denied:' + error.message;
            });
            sendResponse({ asked: true, boot: boot });
            return true;
          }
          return false;
        });
        browser.alarms.onAlarm.addListener(function (alarm) {
          info.events += 1;
          info.last = alarm.name;
          browser.storage.local.set({ events: info.events, last: info.last });
        });
    "#;

    /// The whole runtime, in one test: the engine and its context are one per
    /// process, so a second test would fight this one.
    #[test]
    fn the_extension_runtime_works() {
        // 1. A context of its own runs real script, has no page, and two
        //    contexts share no global.
        let clock = std::time::Instant::now();
        crate::extensions::realm::start().expect("the engine");
        let engine = clock.elapsed();
        {
            let clock = std::time::Instant::now();
            let mut realm = Realm::new("0123456789abcdef0123456789abcdef").expect("a context");
            let created = clock.elapsed();
            println!("G64 timing: engine {engine:?}, context {created:?}");
            assert_eq!(realm.evaluate("1 + 1").unwrap(), "2");
            realm.evaluate("var kept = 'yes';").expect("a declaration");
            assert_eq!(realm.evaluate("kept").unwrap(), "\"yes\"");
            assert_eq!(realm.evaluate("typeof window").unwrap(), "\"undefined\"");
            assert_eq!(realm.evaluate("typeof document").unwrap(), "\"undefined\"");
            assert_eq!(realm.evaluate("typeof Promise").unwrap(), "\"function\"");
            let mut other = Realm::new("22222222222222222222222222222222").expect("a context");
            assert_eq!(other.evaluate("typeof kept").unwrap(), "\"undefined\"");
            // Destroying a context and making it again gives a clean global.
            drop(other);
            drop(realm);
            let mut again = Realm::new("0123456789abcdef0123456789abcdef").expect("a context");
            assert_eq!(again.evaluate("typeof kept").unwrap(), "\"undefined\"");
            assert_eq!(
                again.evaluate("throw new Error('no')").unwrap(),
                "{\"error\":\"Error: no\"}"
            );
            assert_eq!(again.evaluate("6 * 7").unwrap(), "42");

            // G6.4.1: a promise reaction runs in this context. The engine
            // records the job, and the job queue of the context runs it before
            // the next script. This is the case that crashed the browser.
            assert_eq!(
                again
                    .evaluate(
                        "var log = []; Promise.resolve(1).then(function (v) { log.push('a' + v); }); 1"
                    )
                    .expect("a reaction"),
                "1"
            );
            assert_eq!(again.evaluate("log.join(',')").unwrap(), "\"a1\"");
            // A chain of two reactions, in the order of the chain.
            again
                .evaluate(
                    "Promise.resolve(2).then(function (v) { return v * 10; })\n\
                     .then(function (v) { log.push('b' + v); }); 0",
                )
                .expect("a chain");
            assert_eq!(again.evaluate("log.join(',')").unwrap(), "\"a1,b20\"");
            // A rejection reaches `catch`.
            again
                .evaluate(
                    "Promise.reject(new Error('bad')).catch(function (e) { log.push('c' + e.message); }); 0",
                )
                .expect("a rejection");
            assert_eq!(again.evaluate("log.join(',')").unwrap(), "\"a1,b20,cbad\"");
            // `async` and `await`.
            again
                .evaluate(
                    "async function add(v) { var x = await Promise.resolve(v); return x + 1; }\n\
                     add(4).then(function (v) { log.push('d' + v); }); 0",
                )
                .expect("an async function");
            assert_eq!(
                again.evaluate("log.join(',')").unwrap(),
                "\"a1,b20,cbad,d5\""
            );
            // Several jobs, in the order they were queued.
            again
                .evaluate(
                    "log = []; for (var i = 0; i < 3; i++) { Promise.resolve(i).then(function (v) { log.push('e' + v); }); } 0",
                )
                .expect("a queue");
            assert_eq!(again.evaluate("log.join(',')").unwrap(), "\"e0,e1,e2\"");
            // A rejection that nobody handles does not break the context, and
            // the context still runs script after it.
            assert_eq!(
                again.evaluate("Promise.reject(new Error('quiet')); 7").unwrap(),
                "7"
            );
            // A context that used promises is dropped and made again safely.
            let mut with_jobs = Realm::new("33333333333333333333333333333333").expect("a context");
            with_jobs
                .evaluate("var later = []; Promise.resolve(1).then(function () { later.push(1); }); 0")
                .expect("a job");
            with_jobs
                .evaluate("Promise.reject(new Error('kept')); 0")
                .expect("a rejection");
            assert_eq!(with_jobs.evaluate("later.join(',')").unwrap(), "\"1\"");
            assert_eq!(with_jobs.evaluate("typeof log").unwrap(), "\"undefined\"");
            drop(with_jobs);
            assert_eq!(again.evaluate("typeof later").unwrap(), "\"undefined\"");
            assert_eq!(again.evaluate("1 + 1").unwrap(), "2");
        }

        // 2. The manager runs a background context, answers its calls, delivers
        //    a message, and stops it.
        let mut manager = RuntimeManager::new();
        let clock = std::time::Instant::now();
        manager
            .start(&plan(
                "10000000000000000000000000000000",
                r#"
                var seen = [];
                chrome.runtime.onMessage.addListener(function (message, sender, sendResponse) {
                  seen.push(message.kind);
                  sendResponse({ echo: message.kind, from: sender.tab });
                  return true;
                });
                var listener = function (change, area) { seen.push('changed:' + area); };
                chrome.storage.onChanged.addListener(listener);
                chrome.storage.onChanged.removeListener(listener);
                var changed = null;
                chrome.storage.onChanged.addListener(function (changes, area) {
                  changed = area + ':' + changes.count.newValue + '/' + changes.count.oldValue;
                });
                chrome.storage.local.get(['count'], function () {});
                "#,
            ))
            .expect("a background context");
        assert!(manager.is_running("10000000000000000000000000000000"));
        assert_eq!(
            manager.state("10000000000000000000000000000000").label(),
            "running"
        );
        println!("G64 timing: background start {:?}", clock.elapsed());

        // The call of the script is waiting for the browser.
        let calls = manager.drain("10000000000000000000000000000000").expect("calls");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].api, "storage.local.get");
        manager
            .answer(
                "10000000000000000000000000000000",
                &calls[0].request_id,
                true,
                &json!({ "count": 3 }),
            )
            .expect("an answer");

        // A message arrives and a listener answers it.
        let clock = std::time::Instant::now();
        let answer = manager
            .deliver_message(
                "10000000000000000000000000000000",
                &json!({ "message": { "kind": "hello" }, "sender": { "tab": 4 } }),
            )
            .expect("a delivery");
        let round_trip = clock.elapsed();
        assert_eq!(answer, Some("{\"echo\":\"hello\",\"from\":4}".to_string()));
        println!("G64 timing: message round trip {round_trip:?}");

        // G6.4.1: a listener that answers from a promise reaction still
        // answers, because the context runs its jobs before the answer is read.
        manager
            .start(&plan(
                "40000000000000000000000000000000",
                r#"
                chrome.runtime.onMessage.addListener(function (message, sender, sendResponse) {
                  Promise.resolve(message.kind).then(function (kind) {
                    sendResponse({ later: kind });
                  });
                  return true;
                });
                "#,
            ))
            .expect("a context with an async listener");
        assert_eq!(
            manager
                .deliver_message(
                    "40000000000000000000000000000000",
                    &json!({ "message": { "kind": "late" } }),
                )
                .expect("a delivery"),
            Some("{\"later\":\"late\"}".to_string())
        );
        manager.stop("40000000000000000000000000000000");

        // G6.5: several listeners hear one message. A listener that throws does
        // not stop the next one, and the first answer wins.
        manager
            .start(&plan(
                "88888888888888888888888888888888",
                r#"
                var heard = 0;
                chrome.runtime.onMessage.addListener(function () {
                  heard += 1;
                  throw new Error('boom');
                });
                chrome.runtime.onMessage.addListener(function (message) {
                  heard += 1;
                  return { kind: message.kind, heard: heard };
                });
                chrome.runtime.onMessage.addListener(function () { heard += 1; });
                "#,
            ))
            .expect("a context with three listeners");
        assert_eq!(
            manager
                .deliver_message(
                    "88888888888888888888888888888888",
                    &json!({ "message": { "kind": "multi" } }),
                )
                .expect("a delivery"),
            Some("{\"kind\":\"multi\",\"heard\":2}".to_string())
        );
        assert_eq!(
            manager
                .realms
                .get_mut("88888888888888888888888888888888")
                .expect("a context")
                .evaluate("heard")
                .unwrap(),
            "3"
        );
        // A context with no listener answers nothing, and the sender is told so.
        manager
            .start(&plan("99999999999999999999999999999999", "var nothing = true;"))
            .expect("a context without listeners");
        assert_eq!(
            manager
                .deliver_message("99999999999999999999999999999999", &json!({ "message": {} }))
                .expect("a delivery"),
            None
        );
        manager.stop("88888888888888888888888888888888");
        manager.stop("99999999999999999999999999999999");

        // G6.5: the tab events of the browser reach a background context, with
        // the arguments Chrome defines for each of them.
        manager
            .start(&plan(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                r#"
                var tabLog = [];
                var tabListener = function (tab) { tabLog.push('created=' + tab.id); };
                chrome.tabs.onCreated.addListener(tabListener);
                chrome.tabs.onCreated.removeListener(tabListener);
                chrome.tabs.onCreated.addListener(tabListener);
                chrome.tabs.onUpdated.addListener(function (tabId, changeInfo) {
                  tabLog.push('updated=' + tabId + ':' + changeInfo.status);
                });
                chrome.tabs.onRemoved.addListener(function (tabId, info) {
                  tabLog.push('removed=' + tabId + ':' + info.isWindowClosing);
                });
                chrome.tabs.onActivated.addListener(function (info) {
                  tabLog.push('activated=' + info.tabId);
                });
                chrome.runtime.onMessage.addListener(function (message, sender, respond) {
                  respond({ tabLog: tabLog });
                  return true;
                });
                "#,
            ))
            .expect("a context with tab listeners");
        for (event, payload) in [
            (
                "tabs.onCreated",
                json!({ "id": 7, "url": "https://example.com/" }),
            ),
            (
                "tabs.onUpdated",
                json!({ "tabId": 7, "changeInfo": { "status": "complete" } }),
            ),
            ("tabs.onActivated", json!({ "tabId": 7, "windowId": 1 })),
            (
                "tabs.onRemoved",
                json!({ "tabId": 7, "isWindowClosing": false }),
            ),
        ] {
            manager
                .deliver_event("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", event, &payload)
                .expect("an event");
        }
        assert_eq!(
            manager
                .deliver_message(
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    &json!({ "message": {} }),
                )
                .expect("a delivery"),
            Some(
                "{\"tabLog\":[\"created=7\",\"updated=7:complete\",\"activated=7\",\"removed=7:false\"]}"
                    .to_string()
            )
        );
        // A stopped context keeps no listener: a tab event reaches nothing.
        manager.stop("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert!(manager
            .deliver_event(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "tabs.onCreated",
                &json!({ "id": 8 })
            )
            .is_err());

        // A storage change reaches the listener, with the old and the new value.
        manager
            .deliver_event(
                "10000000000000000000000000000000",
                "storage.onChanged",
                &json!({ "changes": { "count": { "oldValue": 1, "newValue": 2 } }, "area": "local" }),
            )
            .expect("an event");
        assert_eq!(
            manager
                .realms
                .get_mut("10000000000000000000000000000000")
                .expect("a context")
                .evaluate("typeof __foxiumEvents")
                .unwrap(),
            "\"object\""
        );
        assert_eq!(
            manager
                .realms
                .get_mut("10000000000000000000000000000000")
                .expect("a context")
                .evaluate("changed")
                .unwrap(),
            "\"local:2/1\""
        );

        // A second extension has a global of its own.
        manager
            .start(&plan("20000000000000000000000000000000", "var only = 1;"))
            .expect("a second context");
        assert_eq!(
            manager
                .deliver_message("20000000000000000000000000000000", &json!({ "message": {} }))
                .expect("a delivery"),
            None
        );

        // A stopped context receives nothing.
        manager.stop("10000000000000000000000000000000");
        assert!(!manager.is_running("10000000000000000000000000000000"));
        assert!(manager
            .deliver_message("10000000000000000000000000000000", &json!({ "message": {} }))
            .is_err());

        // It can start again with a clean global.
        manager
            .start(&plan("10000000000000000000000000000000", "var fresh = true;"))
            .expect("a restart");
        assert!(manager.is_running("10000000000000000000000000000000"));

        // A script that throws makes the context fail, and the reason is kept.
        let mut failing = RuntimeManager::new();
        let error = failing
            .start(&plan("30000000000000000000000000000000", "throw new Error('no');"))
            .expect_err("a failed start");
        assert_eq!(error, "Error: no");
        assert_eq!(
            failing.state("30000000000000000000000000000000").label(),
            "failed"
        );

        manager.stop_all();
        assert!(manager.ids().is_empty());

        // 3. G8 Update 3: a Manifest V3 service worker runs in a worker context
        //    with self, install/activate, Promise API calls, messaging, idle stop
        //    and event wake-up.
        let directory = std::env::temp_dir().join("foxium-g64-worker-test");
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).expect("a directory");
        std::fs::write(
            directory.join("manifest.json"),
            r#"{"manifest_version":3,"name":"worker","version":"1.0",
                "permissions":["storage","alarms"],
                "background":{"service_worker":"worker.js"}}"#,
        )
        .expect("a manifest");
        std::fs::write(
            directory.join("worker.js"),
            r#"
            var lifecycle = [];
            var state = { installs: 0, alarmed: null };
            self.addEventListener('install', function (event) {
              event.waitUntil(browser.storage.local.get(['installs']).then(function (stored) {
                var count = (stored.installs || 0) + 1;
                return browser.storage.local.set({ installs: count }).then(function () {
                  state.installs = count;
                  lifecycle.push('install');
                });
              }));
            });
            self.addEventListener('activate', function (event) {
              event.waitUntil(Promise.resolve().then(function () {
                lifecycle.push('activate');
              }));
            });
            browser.storage.local.get(['installs', 'alarmed']).then(function (stored) {
              state.installs = stored.installs || 0;
              if (stored.alarmed) { state.alarmed = stored.alarmed; }
            });
            browser.alarms.onAlarm.addListener(function (alarm) {
              state.alarmed = alarm.name;
              browser.storage.local.set({ alarmed: alarm.name });
            });
            chrome.runtime.onMessage.addListener(function (message, sender, sendResponse) {
              Promise.resolve().then(function () {
                sendResponse({
                  kind: message.kind,
                  installs: state.installs,
                  alarmed: state.alarmed,
                  selfIsGlobal: self === globalThis,
                  activated: lifecycle.indexOf('activate') >= 0,
                  hasWindow: typeof window !== 'undefined',
                  hasDocument: typeof document !== 'undefined'
                });
              });
              return true;
            });
            "#,
        )
        .expect("a script");
        let worker_id = "44444444444444444444444444444444";
        let root = std::env::temp_dir().join("foxium-g64-profile");
        let _ = std::fs::remove_dir_all(&root);
        let profile = crate::store::Profile::open(&root).expect("a profile");
        let mut registry = crate::extensions::registry::Registry::default();
        registry
            .insert(crate::extensions::registry::InstalledExtension {
                id: worker_id.to_string(),
                name: "worker".to_string(),
                version: "1.0".to_string(),
                description: String::new(),
                source: crate::extensions::registry::InstallSource::Directory,
                directory: directory.to_string_lossy().into_owned(),
                enabled: true,
                permissions: vec!["storage".to_string(), "alarms".to_string()],
                host_permissions: Vec::new(),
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
        let extensions = crate::extension_host::Extensions::new(registry, std::rc::Rc::new(profile));
        extensions
            .start_background(worker_id)
            .expect("a service worker context");
        assert!(extensions.is_background_running(worker_id));
        let settle_worker = || {
            // `background_step` answers storage calls itself and returns only
            // the calls that need the tab model, so repeat a bounded number of
            // passes to let promises that queue another call settle.
            for _ in 0..8 {
                let _ = extensions
                    .background_step(worker_id)
                    .expect("the calls of the service worker");
            }
        };
        settle_worker();
        let answer = extensions
            .deliver_to_background(worker_id, &json!({ "kind": "first" }), &json!({}))
            .expect("a delivery")
            .expect("an answer");
        assert_eq!(answer.get("installs").and_then(Value::as_u64), Some(1), "{answer}");
        assert_eq!(answer.get("selfIsGlobal").and_then(Value::as_bool), Some(true), "{answer}");
        assert_eq!(answer.get("activated").and_then(Value::as_bool), Some(true), "{answer}");
        assert_eq!(answer.get("hasWindow").and_then(Value::as_bool), Some(false), "{answer}");
        assert_eq!(answer.get("hasDocument").and_then(Value::as_bool), Some(false), "{answer}");
        // Idle stop drops the context; an alarm event wakes it again without a
        // second install/activate, and storage still has the first install.
        let stopped = extensions.stop_idle_backgrounds(std::time::Duration::ZERO);
        assert_eq!(stopped, vec![worker_id.to_string()]);
        assert!(!extensions.is_background_running(worker_id));
        extensions
            .background_event(worker_id, "alarms.onAlarm", &json!({ "name": "wake" }))
            .expect("an event wakes the service worker");
        assert!(extensions.is_background_running(worker_id));
        settle_worker();
        let answer = extensions
            .deliver_to_background(worker_id, &json!({ "kind": "woken" }), &json!({}))
            .expect("a delivery")
            .expect("an answer");
        assert_eq!(answer.get("installs").and_then(Value::as_u64), Some(1), "{answer}");
        assert_eq!(answer.get("alarmed").and_then(Value::as_str), Some("wake"), "{answer}");
        assert_eq!(answer.get("activated").and_then(Value::as_bool), Some(false), "{answer}");
        extensions.stop_backgrounds();
        assert!(!extensions.is_background_running(worker_id));
        let _ = std::fs::remove_dir_all(&directory);
        let _ = std::fs::remove_dir_all(&root);

        // 4. G6.4.1: the automatic start. One extension that throws cannot
        //    stop another one, and its failure is kept for the manager.
        let broken = std::env::temp_dir().join("foxium-g641-broken-test");
        let good = std::env::temp_dir().join("foxium-g641-good-test");
        for (directory, script) in [
            (&broken, "throw new Error('broken');"),
            (&good, "var ok = true;"),
        ] {
            let _ = std::fs::remove_dir_all(directory);
            std::fs::create_dir_all(directory).expect("a directory");
            std::fs::write(
                directory.join("manifest.json"),
                r#"{"manifest_version":2,"name":"start","version":"1.0",
                    "background":{"scripts":["background.js"]}}"#,
            )
            .expect("a manifest");
            std::fs::write(directory.join("background.js"), script).expect("a script");
        }
        let broken_id = "55555555555555555555555555555555";
        let good_id = "66666666666666666666666666666666";
        let startup_root = std::env::temp_dir().join("foxium-g641-startup-profile");
        let _ = std::fs::remove_dir_all(&startup_root);
        let startup_profile = crate::store::Profile::open(&startup_root).expect("a profile");
        let mut startup_registry = crate::extensions::registry::Registry::default();
        for (id, name, directory) in [
            (broken_id, "broken-start", &broken),
            (good_id, "good-start", &good),
        ] {
            startup_registry
                .insert(crate::extensions::registry::InstalledExtension {
                    id: id.to_string(),
                    name: name.to_string(),
                    version: "1.0".to_string(),
                    description: String::new(),
                    source: crate::extensions::registry::InstallSource::Directory,
                    directory: directory.to_string_lossy().into_owned(),
                    enabled: true,
                    permissions: Vec::new(),
                    host_permissions: Vec::new(),
                    granted_permissions: Vec::new(),
                    granted_host_permissions: Vec::new(),
                    manifest_version: 2,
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
        }
        let started = crate::extension_host::Extensions::new(
            startup_registry,
            std::rc::Rc::new(startup_profile),
        );
        started.start_backgrounds();
        assert!(started.is_background_running(good_id));
        assert!(!started.is_background_running(broken_id));
        assert_eq!(started.background_state(broken_id).label(), "failed");
        assert!(!started.errors_for(broken_id).is_empty());
        // The other context still answers, so one failure did no damage.
        assert!(started.is_background_running(good_id));
        started.stop_background(good_id);
        assert!(!started.is_background_running(good_id));
        let _ = std::fs::remove_dir_all(&broken);
        let _ = std::fs::remove_dir_all(&good);
        let _ = std::fs::remove_dir_all(&startup_root);

        // 5. G6.5: the permission API of a background context. `getAll` answers
        //    the manifest permissions, `contains` sees only what is granted,
        //    `storage.sync` works, and `request` waits for the user.
        let optional = std::env::temp_dir().join("foxium-g65-optional-test");
        let _ = std::fs::remove_dir_all(&optional);
        std::fs::create_dir_all(&optional).expect("a directory");
        std::fs::write(
            optional.join("manifest.json"),
            r#"{"manifest_version":3,"name":"Optional","version":"1.0",
                "permissions":["storage"],
                "host_permissions":["<all_urls>"],
                "optional_permissions":["tabs"],
                "optional_host_permissions":["https://example.com/*"],
                "background":{"scripts":["background.js"]}}"#,
        )
        .expect("a manifest");
        std::fs::write(
            optional.join("background.js"),
            r#"
            var log = [];
            chrome.runtime.onMessage.addListener(function (message, sender, respond) {
              respond({ log: log });
              return true;
            });
            browser.permissions.getAll().then(function (all) {
              log.push('all=' + all.origins.join('|') + '/' + all.permissions.join('|'));
            });
            browser.permissions.contains({ permissions: ['storage'] }).then(function (yes) {
              log.push('has-storage=' + yes);
            });
            browser.permissions.contains({ permissions: ['tabs'] }).then(function (yes) {
              log.push('has-tabs=' + yes);
            });
            browser.storage.sync.set({ ruffleEnable: true }).then(function () {
              log.push('synced');
            });
            browser.storage.sync.get().then(function (all) {
              log.push('sync=' + (all.ruffleEnable === true));
            });
            browser.permissions.onAdded.addListener(function (granted) {
              log.push('added=' + granted.permissions.join(','));
            });
            browser.permissions.onRemoved.addListener(function (gone) {
              log.push('removed=' + gone.permissions.join(','));
            });
            browser.permissions.request({ permissions: ['tabs'] }).then(function (ok) {
              log.push('asked=' + ok);
            }, function (error) {
              log.push('denied=' + error.message);
            });
            "#,
        )
        .expect("a script");

        let optional_id = "77777777777777777777777777777777";
        let mut optional_registry = crate::extensions::registry::Registry::default();
        optional_registry
            .insert(crate::extensions::registry::InstalledExtension {
                id: optional_id.to_string(),
                name: "optional-start".to_string(),
                version: "1.0".to_string(),
                description: String::new(),
                source: crate::extensions::registry::InstallSource::Directory,
                directory: optional.to_string_lossy().into_owned(),
                enabled: true,
                permissions: vec!["storage".to_string()],
                host_permissions: vec!["<all_urls>".to_string()],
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
        let optional_root = std::env::temp_dir().join("foxium-g65-optional-profile");
        let _ = std::fs::remove_dir_all(&optional_root);
        let optional_profile = crate::store::Profile::open(&optional_root).expect("a profile");
        let optional_ext = crate::extension_host::Extensions::new(
            optional_registry,
            std::rc::Rc::new(optional_profile),
        );
        optional_ext
            .start_background(optional_id)
            .expect("a context with permissions");

        let settle = || {
            for _ in 0..4 {
                if optional_ext
                    .background_step(optional_id)
                    .expect("calls")
                    .is_empty()
                {
                    break;
                }
            }
            for (id, event, payload) in optional_ext.take_events() {
                optional_ext
                    .background_event(&id, &event, &payload)
                    .expect("an event");
            }
        };
        let read_log = || -> Vec<String> {
            let answer = optional_ext
                .deliver_to_background(optional_id, &json!({ "read": true }), &json!({}))
                .expect("a delivery")
                .expect("an answer");
            answer
                .get("log")
                .and_then(Value::as_array)
                .map(|lines| {
                    lines
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };

        settle();
        let log = read_log();
        assert!(log.iter().any(|line| line == "all=<all_urls>/storage"), "{log:?}");
        assert!(log.iter().any(|line| line == "has-storage=true"), "{log:?}");
        assert!(log.iter().any(|line| line == "has-tabs=false"), "{log:?}");
        assert!(log.iter().any(|line| line == "synced"), "{log:?}");
        assert!(log.iter().any(|line| line == "sync=true"), "{log:?}");
        // The request grants nothing by itself: it waits for the user.
        let prompts = optional_ext.take_permission_prompts();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].request.permissions, vec!["tabs"]);
        assert!(!log.iter().any(|line| line.starts_with("asked=")), "{log:?}");
        // The sync write reported the sync area, not the local one.
        let changes = optional_ext.take_storage_changes();
        assert!(
            changes.iter().any(|(_, area, _)| area == "sync"),
            "{changes:?}"
        );

        // The user says yes. The call resolves, `contains` sees it, and the
        // event reaches the listener.
        assert_eq!(
            optional_ext
                .settle_permission_prompt(&prompts[0], true)
                .expect("an answer"),
            None
        );
        settle();
        let log = read_log();
        assert!(log.iter().any(|line| line == "asked=true"), "{log:?}");
        assert!(log.iter().any(|line| line == "added=tabs"), "{log:?}");
        assert!(!log.iter().any(|line| line.starts_with("denied=")), "{log:?}");

        // The gate of the browser: a name outside the list never reaches it.
        assert!(is_background_api("permissions.getAll"));
        assert!(is_background_api("storage.sync.set"));
        assert!(is_background_api("bookmarks.getTree"));
        assert!(is_background_api("tabs.query"));
        assert!(is_background_api("downloads.download"));
        // G7.2: these are real calls of a background context now.
        assert!(is_background_api("scripting.registerContentScripts"));
        assert!(is_background_api("declarativeNetRequest.updateDynamicRules"));
        assert!(is_background_api("contextMenus.create"));
        assert!(is_background_api("alarms.create"));
        assert!(!is_background_api("tabs.someUnknownCall"));
        optional_ext.stop_backgrounds();

        // 6. G7: the browser services of a background context. Each call leaves
        //    the context with the name and arguments the browser answers, and
        //    each answer settles the promise of the script.
        let service_id = "cccccccccccccccccccccccccccccccc";
        let services = std::env::temp_dir().join("foxium-g7-services-test");
        let _ = std::fs::remove_dir_all(&services);
        std::fs::create_dir_all(&services).expect("a directory");
        std::fs::write(
            services.join("manifest.json"),
            r#"{"manifest_version":3,"name":"services","version":"1.0",
                "permissions":["storage","tabs","history","bookmarks","downloads","notifications"],
                "background":{"scripts":["background.js"]}}"#,
        )
        .expect("a manifest");
        std::fs::write(
            services.join("background.js"),
            r#"
            var seen = {};
            chrome.tabs.query({}, function (tabs) { seen.tabs = tabs.length; });
            browser.windows.getCurrent().then(function (window) { seen.window = window.id; });
            chrome.history.search({ text: 'rust' }, function (rows) { seen.history = rows.length; });
            browser.bookmarks.getTree().then(function (tree) { seen.tree = tree.length; });
            chrome.downloads.download({ url: 'https://example.com/f.bin' }, function (id) {
              seen.download = id;
            });
            chrome.action.setBadgeText({ text: '3' }, function () { seen.badge = 'set'; });
            chrome.runtime.onMessage.addListener(function (message, sender, respond) {
              respond('tabs=' + seen.tabs + ' win=' + seen.window + ' hist=' + seen.history
                + ' tree=' + seen.tree + ' dl=' + seen.download + ' badge=' + seen.badge);
              return true;
            });
            "#,
        )
        .expect("a script");
        let mut service_registry = crate::extensions::registry::Registry::default();
        service_registry
            .insert(crate::extensions::registry::InstalledExtension {
                id: service_id.to_string(),
                name: "services".to_string(),
                version: "1.0".to_string(),
                description: String::new(),
                source: crate::extensions::registry::InstallSource::Directory,
                directory: services.to_string_lossy().into_owned(),
                enabled: true,
                permissions: ["storage", "tabs", "history", "bookmarks", "downloads"]
                    .iter()
                    .map(|name| name.to_string())
                    .collect(),
                host_permissions: Vec::new(),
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
        let service_root = std::env::temp_dir().join("foxium-g7-services-profile");
        let _ = std::fs::remove_dir_all(&service_root);
        let service_profile = crate::store::Profile::open(&service_root).expect("a profile");
        let service_ext = crate::extension_host::Extensions::new(
            service_registry,
            std::rc::Rc::new(service_profile),
        );
        service_ext
            .start_background(service_id)
            .expect("a context with the browser services");
        let mut asked: Vec<String> = Vec::new();
        for _ in 0..8 {
            let calls = service_ext
                .background_step(service_id)
                .expect("the calls of the context");
            if calls.is_empty() {
                break;
            }
            for call in calls {
                asked.push(call.api.clone());
                let value = match call.api.as_str() {
                    "tabs.query" => json!([{ "id": 5, "url": "https://example.com/" }]),
                    "windows.getCurrent" => json!({ "id": 1, "tabs": [] }),
                    "history.search" => json!([{ "url": "https://a/", "title": "a" }]),
                    "bookmarks.getTree" => json!([{ "id": "0" }]),
                    "downloads.download" => json!(9),
                    _ => Value::Null,
                };
                service_ext
                    .background_answer(service_id, &call.request_id, true, &value)
                    .expect("the answer of the browser");
            }
        }
        assert_eq!(
            asked,
            vec![
                "tabs.query",
                "windows.getCurrent",
                "history.search",
                "bookmarks.getTree",
                "downloads.download",
                "action.setBadgeText",
            ],
            "every service call reaches the browser with its own name"
        );
        let summary = service_ext
            .deliver_to_background(service_id, &json!({ "read": true }), &json!({}))
            .expect("a delivery")
            .expect("an answer");
        assert_eq!(
            summary,
            json!("tabs=1 win=1 hist=1 tree=1 dl=9 badge=set"),
            "each promise and callback kept the answer of the browser"
        );
        service_ext.stop_backgrounds();
        let _ = std::fs::remove_dir_all(&services);
        let _ = std::fs::remove_dir_all(&service_root);
        let _ = std::fs::remove_dir_all(&optional);
        let _ = std::fs::remove_dir_all(&optional_root);

        // G8 M10 (Update 1): two content scripts in one page keep their own
        // API view, pending call map and response routing.
        {
            use crate::extensions::bridge::{self, ContentScriptSpec};
            let mut page = Realm::new("mixed-page").expect("a page realm");
            page.run(
                "var window = {};\n\
                 var console = { log: function (message) {\n\
                   window.__logs = window.__logs || [];\n\
                   window.__logs.push(String(message));\n\
                 } };\n",
            )
            .expect("the page shim");
            let spec = |id: &str, token: &str, firefox: bool| ContentScriptSpec {
                id: id.to_string(),
                permissions: vec![],
                host_permissions: vec!["http://127.0.0.1:8790/*".to_string()],
                token: token.to_string(),
                locale: "en_US".to_string(),
                messages_json: "{}".to_string(),
                has_action: false,
                manifest_json: "{}".to_string(),
                assets: foxium_engine::assets::extension_url(token, firefox),
                firefox_xray: firefox,
            };
            let a_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let b_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            let a_token = "11111111111111111111111111111111";
            let b_token = "22222222222222222222222222222222";
            let a = spec(a_id, a_token, false);
            let b = spec(b_id, b_token, true);
            let a_script = bridge::injection(
                &a,
                "window.__views = window.__views || {};\n\
                 window.__views.A = [chrome.runtime.id, window.chrome.runtime.id, browser.runtime.id, window.browser.runtime.id, chrome === window.chrome, browser === window.browser].join(',');\n\
                 window.__callA = function () { return chrome.runtime.id + ':' + window.chrome.runtime.id + ':' + browser.runtime.id; };\n\
                 chrome.runtime.getPlatformInfo().then(function (value) { window.__settled = (window.__settled || []).concat(['A:' + value.os]); });",
            );
            let b_script = bridge::injection(
                &b,
                "window.__views = window.__views || {};\n\
                 window.__views.B = [chrome.runtime.id, window.chrome.runtime.id, browser.runtime.id, window.browser.runtime.id, chrome === window.chrome, browser === window.browser].join(',');\n\
                 window.__callB = function () { return chrome.runtime.id + ':' + window.chrome.runtime.id + ':' + browser.runtime.id; };\n\
                 chrome.runtime.getPlatformInfo().then(function (value) { window.__settled = (window.__settled || []).concat(['B:' + value.os]); });",
            );
            page.run(&a_script).expect("first extension injection");
            page.run(&b_script).expect("second extension injection");
            let views = page.evaluate("JSON.stringify(window.__views)").expect("views");
            assert!(views.contains(&format!("{a_id},{a_id},{a_id},{a_id},true,true")), "A keeps its own view: {views}");
            assert!(views.contains(&format!("{b_id},{b_id},{b_id},{b_id},true,true")), "B keeps its own view: {views}");
            assert_eq!(page.evaluate("typeof window.chrome").unwrap(), "\"undefined\"", "no global chrome was installed");
            assert_eq!(page.evaluate("typeof window.browser").unwrap(), "\"undefined\"", "no global browser was installed");
            assert!(page.evaluate("window.__callA()").unwrap().contains(&format!("{a_id}:{a_id}:{a_id}")));
            assert!(page.evaluate("window.__callB()").unwrap().contains(&format!("{b_id}:{b_id}:{b_id}")));
            let logs: Vec<String> = serde_json::from_str(&page.evaluate("window.__logs").unwrap())
                .expect("console calls");
            let mut calls = Vec::new();
            for line in &logs {
                let url = bridge::console_call(line).expect("a bridge call url");
                calls.push(bridge::parse_bridge_url(&url).expect("a parsed call"));
            }
            let call_a = calls.iter().find(|call| call.extension_id == a_id).expect("A call");
            let call_b = calls.iter().find(|call| call.extension_id == b_id).expect("B call");
            // Wrong extension or token cannot settle A's pending call.
            let wrong_id = bridge::response_script(b_id, b_token, &call_a.request_id, true, &json!({"os":"WRONG"}));
            page.run(&wrong_id).expect("wrong extension response");
            let wrong_token = bridge::response_script(a_id, b_token, &call_a.request_id, true, &json!({"os":"WRONG"}));
            page.run(&wrong_token).expect("wrong token response");
            assert_eq!(page.evaluate("window.__settled").unwrap(), "null", "A was not settled by another extension");
            let answer_a = bridge::response_script(a_id, a_token, &call_a.request_id, true, &json!({"os":"POSIX"}));
            page.run(&answer_a).expect("A response");
            let answer_b = bridge::response_script(b_id, b_token, &call_b.request_id, true, &json!({"os":"OTHER"}));
            page.run(&answer_b).expect("B response");
            let settled = page.evaluate("window.__settled").expect("settled");
            assert!(settled.contains("A:POSIX"), "A got its own answer: {settled}");
            assert!(settled.contains("B:OTHER"), "B got its own answer: {settled}");
        }

        // 7. G8 Update 4: lifecycle hardening. The scenarios below are part of
        //    this one test because the JavaScript engine is one per process.
        {
            // Completion marker, idle threshold, event wake and repeated idle
            // restarts (tests 1, 3, 8, 15, 17).
            let id = "41000000000000000000000000000000";
            let (exts, _dir, profile) =
                worker_extension("u4-persist", id, "1.0.0", &[], HARDEN_WORKER);
            let marker = worker_marker(&profile, id);
            exts.start_background(id).expect("a pending worker");
            assert!(exts.is_background_running(id));
            assert!(!marker.exists(), "no marker before install/activate complete");
            assert!(
                exts.stop_idle_backgrounds(Duration::ZERO).is_empty(),
                "an installing worker is not idle-stopped"
            );
            assert!(exts.is_background_running(id));
            settle_calls(&exts, id).expect("settle the lifecycle");
            assert_eq!(
                std::fs::read_to_string(&marker).expect("a marker").trim(),
                "1.0.0"
            );
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            assert_eq!(report["selfIsGlobal"], true, "{report}");
            assert_eq!(report["hasWindow"], false, "{report}");
            assert_eq!(report["hasDocument"], false, "{report}");
            // Fresh activity is not past the 30-second threshold; a zero
            // threshold is the controlled way to simulate elapsed idle time.
            assert!(exts.stop_idle_backgrounds(SERVICE_WORKER_IDLE).is_empty());
            assert!(exts.is_background_running(id));
            let first_generation = exts.background_generation(id);
            assert_eq!(
                exts.stop_idle_backgrounds(Duration::ZERO),
                vec![id.to_string()]
            );
            assert!(!exts.is_background_running(id));
            // An event wakes the worker without a second install/activate.
            exts.background_event(id, "alarms.onAlarm", &json!({ "name": "wake-one" }))
                .expect("an event wakes the worker");
            settle_calls(&exts, id).expect("settle the event");
            assert!(exts.background_generation(id) > first_generation);
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            assert_eq!(report["events"], 1, "{report}");
            assert_eq!(report["last"], "wake-one", "{report}");
            assert_eq!(report["boot"], 1, "a woken worker starts a fresh realm");
            let mut generation = exts.background_generation(id);
            for _ in 0..2 {
                assert_eq!(
                    exts.stop_idle_backgrounds(Duration::ZERO),
                    vec![id.to_string()]
                );
                let answer = worker_message(&exts, id, "ping")
                    .expect("a ping")
                    .expect("an answer");
                assert_eq!(answer["n"], 1, "one delivery to the new worker: {answer}");
                settle_calls(&exts, id).expect("settle the ping");
                assert!(exts.background_generation(id) > generation);
                generation = exts.background_generation(id);
                let report = worker_message(&exts, id, "report")
                    .expect("a report")
                    .expect("an answer");
                assert_eq!(report["installs"], 1, "{report}");
                assert_eq!(report["activates"], 1, "{report}");
                assert_eq!(report["messages"], 1, "{report}");
                assert_eq!(report["boot"], 1, "{report}");
            }
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // Open supported work keeps the worker alive (tests 3, 9, 10).
            let id = "42000000000000000000000000000000";
            let (exts, _dir, profile) =
                worker_extension("u4-busy", id, "1.0.0", &[], HARDEN_WORKER);
            exts.start_background(id).expect("a worker");
            settle_calls(&exts, id).expect("settle the lifecycle");
            let generation = exts.background_generation(id);
            worker_message(&exts, id, "tab")
                .expect("a message")
                .expect("an answer");
            let waiting = settle_calls(&exts, id).expect("the tab call");
            assert_eq!(waiting.len(), 1, "{waiting:?}");
            assert_eq!(waiting[0].api, "tabs.sendMessage");
            assert!(
                waiting[0]
                    .request_id
                    .starts_with(&format!("g{generation}:")),
                "a request id names its generation: {}",
                waiting[0].request_id
            );
            assert!(
                exts.stop_idle_backgrounds(Duration::ZERO).is_empty(),
                "an unanswered tabs.sendMessage keeps the worker alive"
            );
            assert_eq!(exts.background_generation(id), generation);
            assert!(exts.is_background_running(id));
            exts.background_answer(id, &waiting[0].request_id, true, &json!("pong"))
                .expect("the answer");
            settle_calls(&exts, id).expect("settle the answer");
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["tabResult"], "pong", "{report}");
            assert_eq!(
                exts.stop_idle_backgrounds(Duration::ZERO),
                vec![id.to_string()],
                "the worker stops once the work is done"
            );
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // Multiple wake requests, messages and an event during startup;
            // each delivered exactly once (tests 1, 2, 4, 5, 6, 7).
            let id = "43000000000000000000000000000000";
            let (exts, _dir, profile) =
                worker_extension("u4-startup", id, "1.0.0", &[], HARDEN_WORKER);
            exts.start_background(id).expect("a pending worker");
            let generation = exts.background_generation(id);
            assert!(exts.wake_background(id));
            assert!(exts.wake_background(id));
            assert!(exts.wake_background(id));
            assert_eq!(exts.background_generation(id), generation);
            let first = worker_message(&exts, id, "ping")
                .expect("a first message")
                .expect("an answer");
            assert_eq!(first["n"], 1, "{first}");
            assert_eq!(first["boot"], 1, "{first}");
            let second = worker_message(&exts, id, "ping")
                .expect("a second message")
                .expect("an answer");
            assert_eq!(second["n"], 2, "{second}");
            assert_eq!(second["boot"], 1, "{second}");
            exts.background_event(id, "alarms.onAlarm", &json!({ "name": "startup" }))
                .expect("an event during startup");
            settle_calls(&exts, id).expect("settle startup work");
            assert_eq!(exts.background_generation(id), generation);
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            assert_eq!(report["messages"], 2, "{report}");
            assert_eq!(report["events"], 1, "{report}");
            assert_eq!(report["last"], "startup", "{report}");
            assert_eq!(report["boot"], 1, "{report}");
            exts.background_event(id, "alarms.onAlarm", &json!({ "name": "once" }))
                .expect("one event");
            settle_calls(&exts, id).expect("settle the event");
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["events"], 2, "the event is delivered once: {report}");
            assert_eq!(report["last"], "once", "{report}");
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // Top-level failure, meaningful error and recovery (tests 12, 19).
            let id = "44000000000000000000000000000000";
            let (exts, directory, profile) = worker_extension(
                "u4-fail-boot",
                id,
                "1.0.0",
                &[],
                "throw new Error('boot boom');",
            );
            let marker = worker_marker(&profile, id);
            let problem = exts
                .start_background(id)
                .expect_err("a top-level throw fails the start");
            assert!(problem.contains("boot boom"), "{problem}");
            assert_eq!(exts.background_state(id).label(), "failed");
            assert!(!exts.is_background_running(id));
            assert!(!exts.background_ids().contains(&id.to_string()));
            assert!(!exts.errors_for(id).is_empty());
            assert!(!marker.exists(), "a failed start writes no marker");
            let failure = worker_message(&exts, id, "report")
                .expect_err("no receiver for a failed worker");
            assert!(failure.contains("boot boom"), "a meaningful error: {failure}");
            std::fs::write(directory.join("worker.js"), HARDEN_WORKER)
                .expect("a fixed worker");
            assert!(exts.wake_background(id));
            settle_calls(&exts, id).expect("the recovered lifecycle");
            assert!(marker.exists());
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // A throwing install listener fails installation and is not marked
            // complete; a fixed script recovers (tests 12, 19).
            let id = "45000000000000000000000000000000";
            let code = r#"
                self.addEventListener('install', function () {
                  throw new Error('install boom');
                });
                chrome.runtime.onMessage.addListener(function (m, s, r) { r('ok'); return true; });
            "#;
            let (exts, directory, profile) =
                worker_extension("u4-fail-install", id, "1.0.0", &[], code);
            let marker = worker_marker(&profile, id);
            let problem = exts
                .start_background(id)
                .expect_err("an install throw fails the worker");
            assert!(problem.contains("install boom"), "{problem}");
            assert_eq!(exts.background_state(id).label(), "failed");
            assert!(!marker.exists());
            std::fs::write(directory.join("worker.js"), HARDEN_WORKER)
                .expect("a fixed worker");
            assert!(exts.wake_background(id));
            settle_calls(&exts, id).expect("the recovered lifecycle");
            assert!(marker.exists());
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // A rejected waitUntil promise fails the lifecycle after the
            // browser answers the storage call (tests 11, 12, 19).
            let id = "46000000000000000000000000000000";
            let code = r#"
                self.addEventListener('install', function (event) {
                  event.waitUntil(browser.storage.local.get(['x']).then(function () {
                    throw new Error('install rejected');
                  }));
                });
            "#;
            let (exts, directory, profile) =
                worker_extension("u4-fail-reject", id, "1.0.0", &[], code);
            let marker = worker_marker(&profile, id);
            exts.start_background(id)
                .expect("the worker starts with a pending waitUntil");
            assert!(exts.is_background_running(id));
            assert!(!marker.exists(), "a pending lifecycle writes no marker");
            let failed = settle_calls(&exts, id)
                .expect_err("the rejected waitUntil fails the lifecycle");
            assert!(failed.contains("install rejected"), "{failed}");
            assert_eq!(exts.background_state(id).label(), "failed");
            assert!(!exts.is_background_running(id));
            assert!(!marker.exists(), "a rejected waitUntil writes no marker");
            assert!(!exts.background_ids().contains(&id.to_string()));
            std::fs::write(directory.join("worker.js"), HARDEN_WORKER)
                .expect("a fixed worker");
            assert!(exts.wake_background(id));
            settle_calls(&exts, id).expect("the recovered lifecycle");
            assert!(marker.exists());
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // Stale answers from an older worker generation settle nothing
            // (tests 7, 13).
            let id = "47000000000000000000000000000000";
            let (exts, _dir, profile) =
                worker_extension("u4-stale", id, "1.0.0", &[], HARDEN_WORKER);
            exts.start_background(id).expect("a worker");
            settle_calls(&exts, id).expect("settle the lifecycle");
            let old_generation = exts.background_generation(id);
            worker_message(&exts, id, "tab")
                .expect("a message")
                .expect("an answer");
            let old = settle_calls(&exts, id).expect("the old tab call");
            assert_eq!(old.len(), 1, "{old:?}");
            let old_request = old[0].request_id.clone();
            assert!(
                old_request.starts_with(&format!("g{old_generation}:")),
                "{old_request}"
            );
            exts.stop_background(id);
            assert!(exts.wake_background(id));
            settle_calls(&exts, id).expect("settle the new worker");
            let new_generation = exts.background_generation(id);
            assert!(new_generation > old_generation);
            worker_message(&exts, id, "tab")
                .expect("a message")
                .expect("an answer");
            let new = settle_calls(&exts, id).expect("the new tab call");
            assert_eq!(new.len(), 1, "{new:?}");
            let new_request = new[0].request_id.clone();
            assert!(
                new_request.starts_with(&format!("g{new_generation}:")),
                "{new_request}"
            );
            assert_ne!(old_request, new_request);
            exts.background_answer(id, &old_request, true, &json!("STALE"))
                .expect("a stale answer is ignored");
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(
                report["tabResult"], "none",
                "the stale answer did not settle the new worker: {report}"
            );
            exts.background_answer(id, &new_request, true, &json!("FRESH"))
                .expect("the current answer");
            settle_calls(&exts, id).expect("settle the current answer");
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["tabResult"], "FRESH", "{report}");
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // A stale permission prompt from an old worker grants nothing
            // (tests 13, 15).
            let id = "48000000000000000000000000000000";
            let (exts, _dir, profile) =
                worker_extension("u4-stale-prompt", id, "1.0.0", &["tabs"], HARDEN_WORKER);
            exts.start_background(id).expect("a worker");
            settle_calls(&exts, id).expect("settle the lifecycle");
            let old_generation = exts.background_generation(id);
            let answer = worker_message(&exts, id, "ask")
                .expect("a message")
                .expect("an answer");
            assert_eq!(answer["asked"], true, "{answer}");
            settle_calls(&exts, id).expect("the permission call");
            let prompts = exts.take_permission_prompts();
            assert_eq!(prompts.len(), 1, "{prompts:?}");
            let prompt = prompts[0].clone();
            assert_eq!(prompt.generation, old_generation);
            exts.stop_background(id);
            assert!(exts.wake_background(id));
            settle_calls(&exts, id).expect("settle the new worker");
            assert_ne!(exts.background_generation(id), old_generation);
            assert!(exts
                .settle_permission_prompt(&prompt, true)
                .expect("a stale answer")
                .is_none());
            assert!(
                !exts
                    .permissions_contain(id, &json!({ "permissions": ["tabs"] }))
                    .expect("a permission check"),
                "a stale prompt grants nothing"
            );
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // Disable, re-enable, same-version reload, new-version update,
            // browser restart, corrupt marker and uninstall cleanup
            // (tests 13, 14, 15, 16, 17).
            let id = "49000000000000000000000000000000";
            let (exts, directory, profile) =
                worker_extension("u4-life", id, "1.0.0", &[], HARDEN_WORKER);
            let marker = worker_marker(&profile, id);
            exts.start_background(id).expect("a worker");
            settle_calls(&exts, id).expect("settle the lifecycle");
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            // Disable stops the context; enable starts it without a repeated
            // install or activate for the same version.
            let generation = exts.background_generation(id);
            exts.set_enabled(id, false).expect("disable");
            assert!(!exts.is_background_running(id));
            assert_eq!(exts.background_state(id).label(), "stopped");
            assert!(marker.exists(), "disable keeps the completed-version marker");
            exts.set_enabled(id, true).expect("enable");
            assert!(exts.is_background_running(id));
            assert!(exts.background_generation(id) > generation);
            settle_calls(&exts, id).expect("settle the re-enabled worker");
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            // A same-version reload clears the marker and runs the lifecycle.
            exts.reload(id).expect("reload");
            assert!(!exts.is_background_running(id));
            assert!(!marker.exists(), "reload clears the marker");
            assert!(exts.wake_background(id));
            settle_calls(&exts, id).expect("settle the reloaded worker");
            assert_eq!(
                std::fs::read_to_string(&marker).expect("a marker").trim(),
                "1.0.0"
            );
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 2, "{report}");
            assert_eq!(report["activates"], 2, "{report}");
            // A new version runs the lifecycle and records the new version.
            write_worker_manifest(&directory, "u4-life", "2.0.0", &[]);
            exts.registry_mut()
                .get_mut(id)
                .expect("the entry")
                .version = "2.0.0".to_string();
            exts.stop_background(id);
            assert!(exts.wake_background(id));
            settle_calls(&exts, id).expect("settle the updated worker");
            assert_eq!(
                std::fs::read_to_string(&marker).expect("a marker").trim(),
                "2.0.0"
            );
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 3, "{report}");
            assert_eq!(report["activates"], 3, "{report}");
            // A browser restart with the same version skips install/activate.
            exts.save().expect("save the registry");
            let registry = crate::extensions::registry::Registry::load(&profile).value;
            let reopened =
                crate::extension_host::Extensions::new(registry, profile.clone());
            reopened.start_background(id).expect("a worker after restart");
            settle_calls(&reopened, id).expect("settle after restart");
            let report = worker_message(&reopened, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 3, "{report}");
            assert_eq!(report["activates"], 3, "{report}");
            // A damaged marker is ignored and the lifecycle runs again.
            std::fs::write(&marker, "broken\n").expect("a corrupt marker");
            reopened.stop_background(id);
            assert!(reopened.wake_background(id));
            settle_calls(&reopened, id).expect("settle after a corrupt marker");
            assert_eq!(
                std::fs::read_to_string(&marker).expect("a marker").trim(),
                "2.0.0"
            );
            let report = worker_message(&reopened, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 4, "{report}");
            assert_eq!(report["activates"], 4, "{report}");
            // Uninstall stops the worker and removes its lifecycle record.
            reopened.remove(id).expect("remove");
            assert!(!reopened.is_background_running(id));
            assert!(!marker.exists(), "uninstall removes the marker");
            assert!(reopened.get(id).is_none());
            assert!(reopened.background_ids().is_empty());
            reopened.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // An interrupted lifecycle leaves no marker and runs once from the
            // start on the next wake (tests 7, 12, 17).
            let id = "4a000000000000000000000000000000";
            let (exts, _dir, profile) =
                worker_extension("u4-interrupted", id, "1.0.0", &[], HARDEN_WORKER);
            let marker = worker_marker(&profile, id);
            exts.start_background(id).expect("a pending worker");
            assert!(exts.is_background_running(id));
            assert!(!marker.exists());
            exts.stop_background(id);
            assert!(!exts.is_background_running(id));
            assert!(!marker.exists(), "an interrupted install leaves no marker");
            assert!(exts.wake_background(id));
            settle_calls(&exts, id).expect("settle the restarted lifecycle");
            assert!(marker.exists());
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["installs"], 1, "{report}");
            assert_eq!(report["activates"], 1, "{report}");
            exts.stop_backgrounds();
            let _ = std::fs::remove_dir_all(profile.root());
        }

        {
            // MV2 persistent background regression: not idle-stopped, no
            // service-worker marker, storage and messaging still work
            // (tests 18, 19, 20).
            let root = std::env::temp_dir().join("foxium-g64-u4-mv2");
            let _ = std::fs::remove_dir_all(&root);
            let profile = std::rc::Rc::new(crate::store::Profile::open(&root).expect("a profile"));
            let id = "4b000000000000000000000000000000";
            let directory = profile.root().join("extensions").join(id);
            std::fs::create_dir_all(&directory).expect("a directory");
            std::fs::write(
                directory.join("manifest.json"),
                r#"{"manifest_version":2,"name":"mv2-u4","version":"1.0.0",
                    "permissions":["storage"],
                    "background":{"scripts":["background.js"]}}"#,
            )
            .expect("a manifest");
            std::fs::write(
                directory.join("background.js"),
                r#"
                var seen = 0;
                chrome.runtime.onMessage.addListener(function (message, sender, sendResponse) {
                  if (message && message.kind === 'ping') {
                    seen += 1;
                    chrome.storage.local.set({ seen: seen });
                    sendResponse({ n: seen });
                    return true;
                  }
                  if (message && message.kind === 'report') {
                    sendResponse({ n: seen });
                    return true;
                  }
                  return false;
                });
                "#,
            )
            .expect("a script");
            let mut registry = crate::extensions::registry::Registry::default();
            registry
                .insert(crate::extensions::registry::InstalledExtension {
                    id: id.to_string(),
                    name: "mv2-u4".to_string(),
                    version: "1.0.0".to_string(),
                    description: String::new(),
                    source: crate::extensions::registry::InstallSource::Directory,
                    directory: directory.to_string_lossy().into_owned(),
                    enabled: true,
                    permissions: vec!["storage".to_string()],
                    host_permissions: Vec::new(),
                    granted_permissions: Vec::new(),
                    granted_host_permissions: Vec::new(),
                    manifest_version: 2,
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
            let exts = crate::extension_host::Extensions::new(registry, profile.clone());
            exts.start_background(id).expect("an MV2 background");
            settle_calls(&exts, id).expect("settle MV2");
            let answer = worker_message(&exts, id, "ping")
                .expect("a message")
                .expect("an answer");
            assert_eq!(answer["n"], 1, "{answer}");
            settle_calls(&exts, id).expect("settle the storage write");
            assert!(exts.stop_idle_backgrounds(Duration::ZERO).is_empty());
            assert!(exts.is_background_running(id));
            assert!(!worker_marker(&profile, id).exists());
            let report = worker_message(&exts, id, "report")
                .expect("a report")
                .expect("an answer");
            assert_eq!(report["n"], 1, "{report}");
            assert_eq!(
                exts.storage_get(id, &json!("seen"))["seen"],
                1,
                "MV2 storage still works"
            );
            exts.stop_backgrounds();
            assert!(!exts.is_background_running(id));
            let _ = std::fs::remove_dir_all(&root);
        }

        crate::extensions::realm::shutdown();
    }
}

