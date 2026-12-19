//! G7: the browser services an extension may call, in one place.
//!
//! A content script, a background context and an extension document all ask the
//! browser process for the same thing. This module is the one implementation:
//! the page bridge calls it with [`Caller::Tab`], the runtime calls it with
//! [`Caller::Background`]. A capability therefore has one meaning, one gate and
//! one set of tests, whatever asked for it.
//!
//! Nothing here pretends. A call whose service does not exist answers with a
//! sentence that names the limit; a call is answered from the real tab model,
//! the real stores and the real engine.

use std::rc::Rc;

use gtk4::prelude::*;
use serde_json::{json, Value};

use crate::extensions::InstalledExtension;
use crate::store::bookmarks as bookmark_store;
use crate::store::downloads as download_store;
use crate::window::BrowserWindow;

use super::{
    frame_target, scripting_code, scripting_css, scripting_css_script, scripting_result_script,
};

/// Who made a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Caller {
    /// The extension's own background context: no tab, no page.
    Background,
    /// An extension document (its popup or options page): no browser tab.
    Document,
    /// A content script inside the page of this tab.
    Tab(u64),
}

impl Caller {
    /// The tab of the caller, when it has one.
    pub(super) fn tab(self) -> Option<u64> {
        match self {
            Self::Background | Self::Document => None,
            Self::Tab(id) => Some(id),
        }
    }
}

/// The answer to one service call.
pub(super) enum Reply {
    /// Answer now.
    Value(Value),
    /// The call is answered later (a page has to run the script first).
    Later,
}

/// True for every API this module answers. The page bridge and the background
/// runtime use it to choose the shared path over their own.
pub(super) fn is_service_api(api: &str) -> bool {
    matches!(
        api,
        "tabs.query"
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
            | "action.setIcon"
            | "action.getTitle"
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
    )
}

impl BrowserWindow {
    /// Answers one browser-service call: `None` when `api` is not a service.
    ///
    /// `request_id` is the id of the waiting call, so an answer that needs the
    /// page can be matched to it.
    pub(super) fn service_call(
        self: &Rc<Self>,
        entry: &InstalledExtension,
        caller: Caller,
        api: &str,
        args: &Value,
        request_id: &str,
    ) -> Option<Result<Reply, String>> {
        let arg = |index: usize| {
            args.as_array()
                .and_then(|list| list.get(index))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let answer = match api {
            // ------------------------------------------------------------ tabs
            "tabs.query" => Ok(Reply::Value(Value::Array(self.query_tabs(&arg(0))))),
            "tabs.getCurrent" => Ok(Reply::Value(
                caller
                    .tab()
                    .and_then(|tab_id| self.tab_value(tab_id))
                    .unwrap_or(Value::Null),
            )),
            "tabs.get" => {
                let id = tab_id_arg(&arg(0));
                match id.and_then(|id| self.tab_value(id)) {
                    Some(value) => Ok(Reply::Value(value)),
                    None => Err(format!("Foxium: no tab {}", id.unwrap_or(0))),
                }
            }
            "tabs.create" => self.create_tab_call(entry, &arg(0)),
            "tabs.update" => {
                let id = tab_id_arg(&arg(0));
                match id {
                    Some(id) => self.update_tab_call(id, &arg(1)),
                    None => Err("Foxium: tabs.update needs a tab id".into()),
                }
            }
            "tabs.remove" => self.remove_tabs_call(&arg(0)),
            "tabs.reload" => {
                let id = tab_id_arg(&arg(0)).or_else(|| caller.tab());
                match id {
                    Some(id) => self.reload_tab_call(id),
                    None => Err("Foxium: tabs.reload needs a tab id".into()),
                }
            }
            // Manifest V2 forms of `scripting`: the code of a `details` object
            // runs in one tab.
            "tabs.executeScript" => (|| {
                let (target, details) = self.tab_and_details(&arg(0), &arg(1), caller)?;
                self.run_script(entry, caller, target, &details, request_id, false)
            })(),
            "tabs.insertCSS" | "tabs.removeCSS" => (|| {
                let (target, details) = self.tab_and_details(&arg(0), &arg(1), caller)?;
                let insert = api == "tabs.insertCSS";
                self.run_css(entry, caller, target, &details, insert, false)
            })(),
            // --------------------------------------------------------- windows
            "windows.getAll" => Ok(Reply::Value(Value::Array(vec![self.window_value()]))),
            "windows.getCurrent" => Ok(Reply::Value(self.window_value())),
            "windows.get" => {
                let wanted = arg(0).as_u64().unwrap_or(0);
                if wanted != self.window_id_value() {
                    Err(format!("Foxium: there is no window {wanted}"))
                } else {
                    Ok(Reply::Value(self.window_value()))
                }
            }
            "windows.update" => {
                let id = arg(0).as_u64().unwrap_or(0);
                if id != self.window_id_value() {
                    return Some(Err(format!("Foxium: there is no window {id}")));
                }
                if arg(1).get("focused").and_then(Value::as_bool) == Some(true) {
                    self.window.present();
                }
                Ok(Reply::Value(self.window_value()))
            }
            "windows.create" | "windows.remove" => Err(
                "Foxium has one window: windows.create and windows.remove are not supported".into(),
            ),
            // -------------------------------------------------------- scripting
            "scripting.executeScript" => (|| {
                let injection = arg(0);
                let target = self.resolved_target(entry, caller, &injection)?;
                self.run_script(entry, caller, target, &injection, request_id, true)
            })(),
            "scripting.insertCSS" | "scripting.removeCSS" => (|| {
                let injection = arg(0);
                let target = self.resolved_target(entry, caller, &injection)?;
                let insert = api == "scripting.insertCSS";
                self.run_css(entry, caller, target, &injection, insert, true)
            })(),
            // ---------------------------------------------------- notifications
            "notifications.create" => {
                // `create(options)` and `create(id, options)` both arrive with
                // the id first, filled by the prelude when the caller omitted it.
                let id = arg(0).as_str().unwrap_or("").to_string();
                let options = arg(1);
                let title = options
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Foxium extension");
                let body = options.get("message").and_then(Value::as_str).unwrap_or("");
                let id = if id.is_empty() {
                    format!("{}", crate::store::now())
                } else {
                    id
                };
                self.show_notification(&id, title, body);
                Ok(Reply::Value(Value::String(id)))
            }
            "notifications.clear" => {
                if let Some(app) = self.window.application() {
                    app.withdraw_notification(arg(0).as_str().unwrap_or(""));
                }
                Ok(Reply::Value(Value::Bool(true)))
            }
            "notifications.getAll" => Ok(Reply::Value(json!({}))),
            // ------------------------------------------------------------ action
            "action.setBadgeText" => {
                let text = arg(0)
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.extensions.set_badge(&entry.id, &text);
                // G7.2: the badge is one label, not a reason to rebuild the
                // header. The toolbar updates it in place.
                self.refresh_extension_bar();
                Ok(Reply::Value(Value::Null))
            }
            "action.setBadgeBackgroundColor" => {
                let Some(color) = arg(0).get("color").and_then(Self::badge_color) else {
                    return Some(Err(
                        "Foxium: setBadgeBackgroundColor needs a colour".into(),
                    ));
                };
                self.extensions.set_badge_color(&entry.id, &color);
                self.refresh_extension_bar();
                Ok(Reply::Value(Value::Null))
            }
            "action.setTitle" => {
                let title = arg(0)
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.extensions.set_action_title(&entry.id, &title);
                self.refresh_extension_bar();
                Ok(Reply::Value(Value::Null))
            }
            "action.getTitle" => {
                let state = self.extensions.action_state(&entry.id);
                let title = if state.title.is_empty() {
                    entry.name.clone()
                } else {
                    state.title
                };
                Ok(Reply::Value(Value::String(title)))
            }
            "action.setIcon" => {
                let details = arg(0);
                if details.get("imageData").is_some() {
                    return Some(Err(
                        "Foxium: action.setIcon accepts a path, not imageData".into(),
                    ));
                }
                let Some(path) = details.get("path").and_then(Value::as_str) else {
                    return Some(Err("Foxium: action.setIcon needs a path".into()));
                };
                if !crate::extensions::manifest::path_is_safe(path)
                    || !std::path::Path::new(&entry.directory).join(path).is_file()
                {
                    return Some(Err(format!(
                        "Foxium: {path} is not a file inside the extension"
                    )));
                }
                self.extensions
                    .set_action_icon(&entry.id, Some(path.to_string()));
                self.refresh_extension_bar();
                Ok(Reply::Value(Value::Null))
            }
            "action.openPopup" => self.open_action_popup(entry),
            "action.enable" | "action.disable" => {
                let enabled = api == "action.enable";
                let tab = arg(0).as_u64();
                if let Some(tab) = tab
                    && !self.tab_exists(tab)
                {
                    return Some(Err(format!("Foxium: no tab {tab}")));
                }
                self.extensions.set_action_enabled(&entry.id, tab, enabled);
                self.refresh_extension_bar();
                Ok(Reply::Value(Value::Null))
            }
            // -------------------------------------------------------- page action
            "pageAction.show" | "pageAction.hide" | "pageAction.isShown" => {
                let tab = arg(0).as_u64().or(caller.tab()).unwrap_or(0);
                if !self.tab_exists(tab) {
                    return Some(Err(format!("Foxium: no tab {tab}")));
                }
                let shown = api == "pageAction.show";
                if api == "pageAction.isShown" {
                    return Some(Ok(Reply::Value(Value::Bool(
                        self.extensions.page_action_shown(&entry.id, tab),
                    ))));
                }
                self.extensions.show_page_action(&entry.id, tab, shown);
                self.refresh_extension_bar();
                Ok(Reply::Value(Value::Null))
            }
            "pageAction.getTitle" => {
                let state = self.extensions.action_state(&entry.id);
                Ok(Reply::Value(Value::String(if state.title.is_empty() {
                    entry.name.clone()
                } else {
                    state.title
                })))
            }
            "pageAction.setTitle" => {
                let title = arg(0)
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.extensions.set_action_title(&entry.id, &title);
                self.refresh_extension_bar();
                Ok(Reply::Value(Value::Null))
            }
            "pageAction.setIcon" => {
                let details = arg(0);
                let Some(path) = details.get("path").and_then(Value::as_str) else {
                    return Some(Err("Foxium: pageAction.setIcon needs a path".into()));
                };
                if !crate::extensions::manifest::path_is_safe(path)
                    || !std::path::Path::new(&entry.directory).join(path).is_file()
                {
                    return Some(Err(format!(
                        "Foxium: {path} is not a file inside the extension"
                    )));
                }
                self.extensions
                    .set_action_icon(&entry.id, Some(path.to_string()));
                self.refresh_extension_bar();
                Ok(Reply::Value(Value::Null))
            }
            // ------------------------------------------------------- context menus
            "contextMenus.create" => (|| {
                Self::requires(entry, &["contextMenus", "menus"], api)?;
                let id = self.extensions.menu_create(&entry.id, &arg(0))?;
                self.refresh_page_menu_entries();
                Ok(Reply::Value(Value::String(id)))
            })(),
            "contextMenus.update" => (|| {
                Self::requires(entry, &["contextMenus", "menus"], api)?;
                let id = Self::menu_id(&arg(0))?;
                self.extensions.menu_update(&entry.id, &id, &arg(1))?;
                self.refresh_page_menu_entries();
                Ok(Reply::Value(Value::Null))
            })(),
            "contextMenus.remove" | "contextMenus.removeAll" => (|| {
                Self::requires(entry, &["contextMenus", "menus"], api)?;
                if api == "contextMenus.removeAll" {
                    self.extensions.menu_remove_all(&entry.id);
                } else {
                    let id = Self::menu_id(&arg(0))?;
                    self.extensions.menu_remove(&entry.id, &id)?;
                }
                self.refresh_page_menu_entries();
                Ok(Reply::Value(Value::Null))
            })(),
            // -------------------------------------------------------------- alarms
            "alarms.create" => (|| {
                Self::requires(entry, &["alarms"], api)?;
                let first = arg(0);
                let name = first.as_str().unwrap_or("");
                self.extensions.alarm_create(&entry.id, name, &arg(1))?;
                self.schedule_alarms();
                Ok(Reply::Value(Value::Null))
            })(),
            "alarms.get" => (|| {
                Self::requires(entry, &["alarms"], api)?;
                let first = arg(0);
                let name = first.as_str().unwrap_or("");
                Ok(Reply::Value(
                    self.extensions
                        .alarm_get(&entry.id, name)
                        .map(|alarm| alarm.to_json())
                        .unwrap_or(Value::Null),
                ))
            })(),
            "alarms.getAll" => (|| {
                Self::requires(entry, &["alarms"], api)?;
                Ok(Reply::Value(Value::Array(
                    self.extensions
                        .alarm_list(&entry.id)
                        .into_iter()
                        .map(|alarm| alarm.to_json())
                        .collect(),
                )))
            })(),
            "alarms.clear" => (|| {
                Self::requires(entry, &["alarms"], api)?;
                let first = arg(0);
                let name = first.as_str().unwrap_or("");
                Ok(Reply::Value(Value::Bool(
                    self.extensions.alarm_clear(&entry.id, name),
                )))
            })(),
            "alarms.clearAll" => (|| {
                Self::requires(entry, &["alarms"], api)?;
                Ok(Reply::Value(Value::Bool(
                    self.extensions.alarm_clear_all(&entry.id),
                )))
            })(),
            // ---------------------------------------------------- dynamic scripts
            "scripting.registerContentScripts" => (|| {
                Self::requires(entry, &["scripting"], api)?;
                self.extensions.register_scripts(&entry.id, &arg(0))?;
                Ok(Reply::Value(Value::Null))
            })(),
            "scripting.getRegisteredContentScripts" => (|| {
                Self::requires(entry, &["scripting"], api)?;
                let wanted = arg(0)
                    .get("ids")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let ids: Vec<String> = wanted
                    .iter()
                    .filter_map(|id| id.as_str().map(str::to_string))
                    .collect();
                Ok(Reply::Value(Value::Array(
                    self.extensions
                        .registered_scripts(&entry.id)
                        .into_iter()
                        .filter(|script| ids.is_empty() || ids.contains(&script.id))
                        .map(|script| script.to_json())
                        .collect(),
                )))
            })(),
            "scripting.unregisterContentScripts" => (|| {
                Self::requires(entry, &["scripting"], api)?;
                self.extensions.unregister_scripts(&entry.id, &arg(0))?;
                Ok(Reply::Value(Value::Null))
            })(),
            "scripting.updateContentScripts" => (|| {
                Self::requires(entry, &["scripting"], api)?;
                self.extensions.update_scripts(&entry.id, &arg(0))?;
                Ok(Reply::Value(Value::Null))
            })(),
            // ------------------------------------------------------ network rules
            "declarativeNetRequest.updateDynamicRules" => (|| {
                Self::requires(
                    entry,
                    &[
                        "declarativeNetRequest",
                        "declarativeNetRequestWithHostAccess",
                        "declarativeNetRequestFeedback",
                    ],
                    api,
                )?;
                let details = arg(0);
                let add = details.get("addRules").cloned().unwrap_or(Value::Null);
                let remove = details.get("removeRuleIds").cloned().unwrap_or(Value::Null);
                self.extensions
                    .update_dynamic_rules(&entry.id, &add, &remove)?;
                self.apply_network_rules();
                Ok(Reply::Value(Value::Null))
            })(),
            "declarativeNetRequest.updateSessionRules" => (|| {
                Self::requires(
                    entry,
                    &[
                        "declarativeNetRequest",
                        "declarativeNetRequestWithHostAccess",
                        "declarativeNetRequestFeedback",
                    ],
                    api,
                )?;
                let details = arg(0);
                let add = details.get("addRules").cloned().unwrap_or(Value::Null);
                let remove = details.get("removeRuleIds").cloned().unwrap_or(Value::Null);
                self.extensions
                    .update_session_rules(&entry.id, &add, &remove)?;
                self.apply_network_rules();
                Ok(Reply::Value(Value::Null))
            })(),
            "declarativeNetRequest.getDynamicRules" => (|| {
                Self::requires(
                    entry,
                    &[
                        "declarativeNetRequest",
                        "declarativeNetRequestWithHostAccess",
                        "declarativeNetRequestFeedback",
                    ],
                    api,
                )?;
                Ok(Reply::Value(Value::Array(
                    self.extensions.dynamic_rules(&entry.id),
                )))
            })(),
            "declarativeNetRequest.getSessionRules" => (|| {
                Self::requires(
                    entry,
                    &[
                        "declarativeNetRequest",
                        "declarativeNetRequestWithHostAccess",
                        "declarativeNetRequestFeedback",
                    ],
                    api,
                )?;
                Ok(Reply::Value(Value::Array(
                    self.extensions.session_rules(&entry.id),
                )))
            })(),
            "declarativeNetRequest.getEnabledRulesets" => Ok(Reply::Value(Value::Array(
                read_manifest(entry)
                    .and_then(|manifest| manifest.declarative_net_request)
                    .map(|request| {
                        request
                            .rule_resources
                            .into_iter()
                            .filter(|resource| resource.enabled)
                            .map(|resource| Value::String(resource.id))
                            .collect()
                    })
                    .unwrap_or_default(),
            ))),
            "declarativeNetRequest.updateEnabledRulesets" => Err(
                "Foxium: the static rule sets of a package cannot be switched at run time; the manifest decides"
                    .into(),
            ),
            "declarativeNetRequest.isRegexSupported" => Ok(Reply::Value(json!({
                "isSupported": false,
                "reason": "Foxium does not evaluate a regular expression rule; use urlFilter"
            }))),
            // ----------------------------------------------------- tabs (extended)
            "tabs.duplicate" => {
                let id = tab_id_arg(&arg(0)).or_else(|| caller.tab());
                let Some(id) = id else {
                    return Some(Err("Foxium: tabs.duplicate needs a tab id".into()));
                };
                let url = match self.tab_value(id) {
                    Some(value) => value
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    None => return Some(Err(format!("Foxium: no tab {id}"))),
                };
                self.create_tab_call(entry, &json!({ "url": url }))
            }
            "tabs.move" => (|| {
                let ids: Vec<u64> = match &arg(0) {
                    Value::Array(items) => items.iter().filter_map(tab_id_arg).collect(),
                    other => tab_id_arg(other).into_iter().collect(),
                };
                if ids.len() != 1 {
                    return Err(
                        "Foxium: tabs.move moves one tab at a time here; a group is not supported"
                            .into(),
                    );
                }
                let index = arg(1).get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if !self.move_tab(ids[0], index) {
                    return Err(format!("Foxium: no tab {}", ids[0]));
                }
                Ok(Reply::Value(self.tab_value(ids[0]).unwrap_or(Value::Null)))
            })(),
            // ----------------------------------------------------------- history
            "history.search" => Ok(Reply::Value(Value::Array(self.history_search(&arg(0))))),
            "history.addUrl" => (|| {
                let first = arg(0);
                let url = first
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Foxium: history.addUrl needs a url".to_string())?;
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err("Foxium: only http and https visits are recorded".to_string());
                }
                let title = first.get("title").and_then(Value::as_str).unwrap_or("");
                self.history.borrow_mut().record(url, title);
                self.save_history();
                Ok(Reply::Value(Value::Null))
            })(),
            "history.deleteUrl" => {
                let first = arg(0);
                let wanted = first.get("url").and_then(Value::as_str).unwrap_or("");
                let removed = {
                    let mut history = self.history.borrow_mut();
                    let ids: Vec<u64> = history
                        .visits
                        .iter()
                        .filter(|visit| visit.url == wanted)
                        .map(|visit| visit.id)
                        .collect();
                    ids.iter()
                        .filter(|id| history.remove(**id))
                        .count()
                };
                if removed > 0 {
                    self.save_history();
                }
                Ok(Reply::Value(Value::Null))
            }
            "history.deleteAll" => {
                let removed = self.history.borrow_mut().clear();
                if removed > 0 {
                    self.save_history();
                }
                Ok(Reply::Value(Value::Null))
            }
            // --------------------------------------------------------- bookmarks
            "bookmarks.search" => Ok(Reply::Value(Value::Array(self.bookmark_search(&arg(0))))),
            "bookmarks.get" => {
                let id = arg(0).as_u64().or_else(|| arg(0).as_str().and_then(|s| s.parse().ok()));
                match id.and_then(|id| self.bookmark_by_id(id)) {
                    Some(value) => Ok(Reply::Value(Value::Array(vec![value]))),
                    None => Err("Foxium: no such bookmark".into()),
                }
            }
            "bookmarks.getTree" => Ok(Reply::Value(json!([self.bookmark_tree()]))),
            "bookmarks.create" => (|| {
                let first = arg(0);
                let title = first.get("title").and_then(Value::as_str).unwrap_or("");
                let url = first
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Foxium: bookmarks.create needs a url".to_string())?;
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err("Foxium: only http and https bookmarks are saved".to_string());
                }
                let parent = bookmark_parent(&first);
                let id = {
                    let mut store = self.bookmark_store.borrow_mut();
                    store.add(title, url, parent)
                };
                self.save_bookmarks();
                self.rebuild_bookmarks_bar();
                Ok(Reply::Value(self.bookmark_by_id(id).unwrap_or(Value::Null)))
            })(),
            "bookmarks.remove" => {
                let ids: Vec<u64> = match &arg(0) {
                    Value::Array(items) => items.iter().filter_map(bookmark_id).collect(),
                    other => bookmark_id(other).into_iter().collect(),
                };
                let mut removed = 0;
                {
                    let mut store = self.bookmark_store.borrow_mut();
                    for id in &ids {
                        if store.remove(*id) {
                            removed += 1;
                        }
                    }
                }
                if removed > 0 {
                    self.save_bookmarks();
                    self.rebuild_bookmarks_bar();
                }
                Ok(Reply::Value(Value::Null))
            }
            "bookmarks.update" => (|| {
                let id = bookmark_id(&arg(0))
                    .ok_or_else(|| "Foxium: no such bookmark".to_string())?;
                let changes = arg(1);
                let title = changes.get("title").and_then(Value::as_str);
                let url = changes.get("url").and_then(Value::as_str);
                let (old_title, old_url) = {
                    let store = self.bookmark_store.borrow();
                    match store.bookmark(id) {
                        Some(bookmark) => (bookmark.title.clone(), bookmark.url.clone()),
                        None => return Err("Foxium: no such bookmark".to_string()),
                    }
                };
                {
                    let mut store = self.bookmark_store.borrow_mut();
                    store.update(id, title.unwrap_or(&old_title), url.unwrap_or(&old_url));
                }
                self.save_bookmarks();
                self.rebuild_bookmarks_bar();
                Ok(Reply::Value(self.bookmark_by_id(id).unwrap_or(Value::Null)))
            })(),
            // --------------------------------------------------------- downloads
            "downloads.download" => (|| {
                let first = arg(0);
                let url = first
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Foxium: downloads.download needs a url".to_string())?;
                match self.download_from_extension(entry, url) {
                    Some(id) => Ok(Reply::Value(json!(id))),
                    None => Err("Foxium: the download did not start".to_string()),
                }
            })(),
            "downloads.search" => {
                let filter = arg(0);
                let query = filter.get("query").and_then(Value::as_str).unwrap_or("");
                let store = self.downloads.borrow();
                let mut out = Vec::new();
                for record in store.records.iter().rev() {
                    if !query.is_empty()
                        && !record.name.to_lowercase().contains(&query.to_lowercase())
                        && !record.url.to_lowercase().contains(&query.to_lowercase())
                    {
                        continue;
                    }
                    out.push(json!({
                        "id": record.id,
                        "filename": record.path,
                        "url": record.url,
                        "state": match record.state {
                            download_store::State::Running => "in_progress",
                            download_store::State::Done => "complete",
                            download_store::State::Failed => "interrupted",
                            download_store::State::Cancelled => "interrupted",
                        },
                        "bytesReceived": record.received,
                        "totalBytes": record.total.unwrap_or(0),
                        "error": record.error,
                        "startTime": record.started.to_string(),
                    }));
                    if out.len() >= 100 {
                        break;
                    }
                }
                Ok(Reply::Value(Value::Array(out)))
            }
            "downloads.cancel" => {
                let id = arg(0).as_u64().unwrap_or(0);
                self.cancel_download(id);
                Ok(Reply::Value(Value::Null))
            }
            "downloads.erase" => {
                let id = arg(0)
                    .get("id")
                    .and_then(Value::as_u64)
                    .or_else(|| arg(0).as_u64())
                    .unwrap_or(0);
                let erased = {
                    let mut store = self.downloads.borrow_mut();
                    let before = store.records.len();
                    store.records.retain(|record| record.id != id);
                    before != store.records.len()
                };
                if erased {
                    self.save_downloads();
                }
                Ok(Reply::Value(Value::Null))
            }
            _ => return None,
        };
        Some(answer)
    }

    /// The `contextMenus` id of a call, as text.
fn menu_id(value: &Value) -> Result<String, String> {
    match value {
        Value::String(id) if !id.is_empty() => Ok(id.clone()),
        Value::Number(number) => Ok(number.to_string()),
        _ => Err("Foxium: a contextMenus call needs a menu item id".into()),
    }
}

/// A badge colour from either form Chromium accepts: a CSS string, or
/// `[red, green, blue, alpha]` with 0–255 channels.
fn badge_color(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        let text = text.trim();
        if !text.is_empty() && text.len() <= 32 {
            return Some(text.to_string());
        }
        return None;
    }
    let list = value.as_array()?;
    if list.len() < 3 {
        return None;
    }
    let mut channels = [0u8; 3];
    for (index, channel) in channels.iter_mut().enumerate() {
        *channel = u8::try_from(list.get(index)?.as_u64()?).ok()?;
    }
    Some(format!("#{:02x}{:02x}{:02x}", channels[0], channels[1], channels[2]))
}

/// Refuses a call whose permission the extension does not hold. The check is
/// here, in the browser process, so a page cannot skip it.
fn requires(entry: &InstalledExtension, names: &[&str], api: &str) -> Result<(), String> {
    if names
        .iter()
        .any(|name| entry.permissions.iter().any(|held| held == name))
    {
        return Ok(());
    }
    Err(format!(
        "Foxium: the \"{}\" permission is required for {api}",
        names[0]
    ))
}

/// The tab of a `tabs.*` or `scripting.*` call, plus the details object.
    fn tab_and_details(
        &self,
        first: &Value,
        second: &Value,
        caller: Caller,
    ) -> Result<(u64, Value), String> {
        match first {
            Value::Number(_) => {
                let id = tab_id_arg(first).ok_or("Foxium: the tab id is not valid")?;
                Ok((id, second.clone()))
            }
            Value::Object(_) => match caller.tab() {
                Some(id) => Ok((id, first.clone())),
                None => Err(
                    "Foxium: a background call needs the tab id as its first argument".into(),
                ),
            },
            _ => match caller.tab() {
                Some(id) => Ok((id, second.clone())),
                None => Err("Foxium: the call has no tab".into()),
            },
        }
    }

    /// The tab a `scripting.*` call runs in.
    ///
    /// A content script's own tab always works. Any other tab, and any tab for
    /// a background caller, needs a host permission that covers its address.
    fn resolved_target(
        &self,
        entry: &InstalledExtension,
        caller: Caller,
        injection: &Value,
    ) -> Result<u64, String> {
        let wanted = injection
            .get("target")
            .and_then(|target| target.get("tabId"))
            .and_then(Value::as_u64)
            .or(caller.tab())
            .or_else(|| Some(u64::from(self.model.borrow().active().id)));
        let target = wanted.ok_or("Foxium: there is no tab to run the script in")?;
        let url = self
            .model
            .borrow()
            .tabs()
            .iter()
            .find(|tab| u64::from(tab.id) == target)
            .map(|tab| tab.url.clone())
            .ok_or_else(|| format!("Foxium: no tab {target}"))?;
        if caller.tab() == Some(target) {
            return Ok(target);
        }
        if !crate::extensions::manifest::matches_any(&entry.host_permissions, &url) {
            return Err(format!("Foxium: the extension has no host permission for {url}"));
        }
        Ok(target)
    }

    /// Runs `tabs.executeScript` or `scripting.executeScript`: the code runs
    /// in the selected frames and world, and each frame's value settles the
    /// waiting call.
    fn run_script(
        self: &Rc<Self>,
        entry: &InstalledExtension,
        caller: Caller,
        target: u64,
        details: &Value,
        request_id: &str,
        scripting_api: bool,
    ) -> Result<Reply, String> {
        let code = scripting_code(entry, details)?;
        let (all_frames, frame_ids) = frame_target(details, scripting_api)?;
        let world = if scripting_api {
            match details.get("world").and_then(Value::as_str) {
                None => Some(entry.id.as_str()),
                Some(text) => match crate::extensions::manifest::ScriptWorld::parse(text) {
                    Some(crate::extensions::manifest::ScriptWorld::Isolated) => {
                        Some(entry.id.as_str())
                    }
                    Some(crate::extensions::manifest::ScriptWorld::Main) => None,
                    None => {
                        return Err(format!(
                            "Foxium: the script world \"{text}\" is not supported; use ISOLATED or MAIN"
                        ));
                    }
                },
            }
        } else {
            Some(entry.id.as_str())
        };
        let tag = format!("scriptres:{target}:{request_id}");
        let call = crate::extensions::bridge::BridgeCall {
            extension_id: entry.id.clone(),
            request_id: request_id.to_string(),
            api: "scripting.executeScript".to_string(),
            args: Value::Array(Vec::new()),
            token: String::new(),
        };
        self.script_calls.borrow_mut().insert(tag.clone(), call);
        self.script_owners.borrow_mut().insert(tag.clone(), caller);
        if let Err(error) = self.engine.inspect_frames(
            target,
            &scripting_result_script(&code),
            &tag,
            world,
            all_frames,
            &frame_ids,
        ) {
            self.script_calls.borrow_mut().remove(&tag);
            self.script_owners.borrow_mut().remove(&tag);
            return Err(error.to_string());
        }
        Ok(Reply::Later)
    }

    /// Inserts or removes one style sheet in the selected frames of a tab.
    fn run_css(
        self: &Rc<Self>,
        entry: &InstalledExtension,
        _caller: Caller,
        target: u64,
        details: &Value,
        insert: bool,
        scripting_api: bool,
    ) -> Result<Reply, String> {
        let css = scripting_css(entry, details)?;
        let (all_frames, frame_ids) = frame_target(details, scripting_api)?;
        let tag = format!(
            "extcss:{}:{}",
            entry.id,
            if insert { "insert" } else { "remove" }
        );
        self.engine
            .inspect_frames(
                target,
                &scripting_css_script(&entry.id, &css, insert),
                &tag,
                Some(&entry.id),
                all_frames,
                &frame_ids,
            )
            .map_err(|error| error.to_string())?;
        Ok(Reply::Value(Value::Null))
    }

    /// Shows the popup document of an extension's toolbar button.
    fn open_action_popup(
        self: &Rc<Self>,
        entry: &InstalledExtension,
    ) -> Result<Reply, String> {
        let path = popup_document(entry)
            .ok_or_else(|| "Foxium: this extension has no popup".to_string())?;
        self.open_extension_document(entry, &path, true)?;
        Ok(Reply::Value(Value::Null))
    }

    /// Opens the options page of an extension, when its manifest names one.
    pub(super) fn open_options_document(
        self: &Rc<Self>,
        entry: &InstalledExtension,
    ) -> Result<(), String> {
        let path = read_manifest(entry)
            .and_then(|manifest| manifest.options_page.map(|options| options.page))
            .ok_or_else(|| "Foxium: this extension has no options page".to_string())?;
        self.open_extension_document(entry, &path, false)
    }

    /// Creates a tab, then loads `url` when the call names one.
    fn create_tab_call(
        self: &Rc<Self>,
        entry: &InstalledExtension,
        props: &Value,
    ) -> Result<Reply, String> {
        let before: Vec<u32> = self.model.borrow().tabs().iter().map(|tab| tab.id).collect();
        self.new_tab();
        let created = self
            .model
            .borrow()
            .tabs()
            .iter()
            .map(|tab| tab.id)
            .find(|id| !before.contains(id))
            .ok_or_else(|| "Foxium: the tab was not created".to_string())?;
        if let Some(url) = props.get("url").and_then(Value::as_str) {
            if url.starts_with("http://") || url.starts_with("https://") {
                if let Err(error) = self.engine.navigate(u64::from(created), url) {
                    tracing::warn!(%error, %url, "the extension's new tab cannot load its page");
                    self.extensions
                        .record_error(&format!("ext:{}", entry.id), &error.to_string());
                }
            }
        }
        Ok(Reply::Value(
            self.tab_value(u64::from(created)).unwrap_or(Value::Null),
        ))
    }

    /// Activates a tab and/or loads an address in it.
    fn update_tab_call(self: &Rc<Self>, id: u64, props: &Value) -> Result<Reply, String> {
        let known = self
            .model
            .borrow()
            .tabs()
            .iter()
            .any(|tab| u64::from(tab.id) == id);
        if !known {
            return Err(format!("Foxium: no tab {id}"));
        }
        if props.get("active").and_then(Value::as_bool) == Some(true) {
            self.select_tab(id as u32);
        }
        if let Some(url) = props.get("url").and_then(Value::as_str) {
            if url.starts_with("http://") || url.starts_with("https://") {
                let _ = self.engine.navigate(id, url);
                if let Some(tab) = self.model.borrow_mut().get_mut(id as u32) {
                    tab.url = url.to_string();
                }
                self.refresh();
            }
        }
        Ok(Reply::Value(self.tab_value(id).unwrap_or(Value::Null)))
    }

    /// Closes one tab or a list of tabs.
    fn remove_tabs_call(self: &Rc<Self>, value: &Value) -> Result<Reply, String> {
        let ids: Vec<u64> = match value {
            Value::Array(items) => items
                .iter()
                .filter_map(tab_id_arg)
                .collect(),
            other => tab_id_arg(other).into_iter().collect(),
        };
        if ids.is_empty() {
            return Err("Foxium: tabs.remove needs a tab id".into());
        }
        let known: Vec<u64> = {
            let model = self.model.borrow();
            ids.iter()
                .copied()
                .filter(|id| model.tabs().iter().any(|tab| u64::from(tab.id) == *id))
                .collect()
        };
        if known.is_empty() {
            return Err(format!("Foxium: no tab {}", ids[0]));
        }
        for id in &known {
            self.close_tab(*id as u32);
        }
        Ok(Reply::Value(Value::Null))
    }

    /// Reloads one tab: the active one through the toolbar path, any other by
    /// loading its own address again.
    fn reload_tab_call(self: &Rc<Self>, id: u64) -> Result<Reply, String> {
        let active = u64::from(self.model.borrow().active().id);
        if id == active {
            self.navigation_action(foxium_engine::protocol::NavAction::Reload);
            return Ok(Reply::Value(Value::Null));
        }
        let url = self
            .model
            .borrow()
            .tabs()
            .iter()
            .find(|tab| u64::from(tab.id) == id)
            .map(|tab| tab.url.clone())
            .ok_or_else(|| format!("Foxium: no tab {id}"))?;
        if url.is_empty() {
            return Err(format!("Foxium: no tab {id}"));
        }
        self.engine
            .navigate(id, &url)
            .map_err(|error| error.to_string())?;
        Ok(Reply::Value(Value::Null))
    }

    /// Saves the history file, with the same message the manager gives.
    fn save_history(&self) {
        if let Err(error) = self.history.borrow().save(&self.profile) {
            self.status
                .set_message(&format!("Could not save the history: {error}"));
        }
    }

    /// Saves the bookmark file.
    fn save_bookmarks(&self) {
        if let Err(error) = self.bookmark_store.borrow().save(&self.profile) {
            self.status
                .set_message(&format!("Could not save the bookmark: {error}"));
        }
    }

    /// Starts a download an extension asked for, and answers its record id.
    fn download_from_extension(
        self: &Rc<Self>,
        entry: &InstalledExtension,
        url: &str,
    ) -> Option<u64> {
        if let Err(reason) = crate::download::check_url(url) {
            self.extensions
                .record_error(&format!("ext:{}", entry.id), &reason);
            return None;
        }
        self.start_download(url)
    }

    /// The whole window, as `windows.*` describes it.
    fn window_value(&self) -> Value {
        json!({
            "id": self.window_id_value(),
            "focused": self.window.is_active(),
            "type": "normal",
            "state": "normal",
            "tabs": self.query_tabs(&Value::Null),
        })
    }

    /// Every visit that matches a `history.search` query.
    fn history_search(&self, query: &Value) -> Vec<Value> {
        let text = query.get("text").and_then(Value::as_str).unwrap_or("");
        let start = query.get("startTime").and_then(Value::as_u64).unwrap_or(0);
        let end = query.get("endTime").and_then(Value::as_u64).unwrap_or(u64::MAX);
        let limit = query
            .get("maxResults")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .min(1000) as usize;
        let history = self.history.borrow();
        let mut out = Vec::new();
        for visit in history.visits.iter().rev() {
            if visit.time < start || visit.time > end {
                continue;
            }
            if !text.is_empty()
                && !visit.url.to_lowercase().contains(&text.to_lowercase())
                && !visit.title.to_lowercase().contains(&text.to_lowercase())
            {
                continue;
            }
            out.push(json!({
                "id": visit.id.to_string(),
                "url": visit.url,
                "title": visit.title,
                "lastVisitTime": visit.time * 1000,
                "visitCount": 1,
                "typedCount": 0,
            }));
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// The bookmarks that match a `bookmarks.search` query.
    fn bookmark_search(&self, query: &Value) -> Vec<Value> {
        let text = match query {
            Value::String(text) => text.clone(),
            other => other
                .get("query")
                .or_else(|| other.get("url"))
                .or_else(|| other.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
        let store = self.bookmark_store.borrow();
        let mut out = Vec::new();
        for bookmark in store.bookmarks.iter().rev() {
            if !text.is_empty()
                && !bookmark.url.to_lowercase().contains(&text.to_lowercase())
                && !bookmark.title.to_lowercase().contains(&text.to_lowercase())
            {
                continue;
            }
            out.push(bookmark_value(bookmark));
            if out.len() >= 200 {
                break;
            }
        }
        out
    }

    /// One bookmark, as `chrome.bookmarks` describes it.
    fn bookmark_by_id(&self, id: u64) -> Option<Value> {
        let store = self.bookmark_store.borrow();
        store.bookmark(id).map(bookmark_value)
    }

    /// The whole bookmark tree: the bar, its folders and their pages.
    fn bookmark_tree(&self) -> Value {
        let store = self.bookmark_store.borrow();
        let mut bar = Vec::new();
        for bookmark in store.in_folder(None) {
            bar.push(bookmark_value(bookmark));
        }
        for folder in &store.folders {
            let mut children = Vec::new();
            for bookmark in store.in_folder(Some(folder.id)) {
                children.push(bookmark_value(bookmark));
            }
            bar.push(json!({
                "id": format!("folder:{}", folder.id),
                "title": folder.name,
                "children": children,
            }));
        }
        json!({
            "id": "0",
            "title": "",
            "children": [{
                "id": "1",
                "parentId": "0",
                "title": "Bookmarks bar",
                "children": bar,
            }],
        })
    }
}

/// The manifest of an installed extension, read again from its copy.
fn read_manifest(
    entry: &InstalledExtension,
) -> Option<crate::extensions::manifest::Manifest> {
    let path = std::path::Path::new(&entry.directory).join("manifest.json");
    let text = std::fs::read_to_string(path).ok()?;
    crate::extensions::manifest::parse(&text).ok()
}

/// The popup document of an extension, when its manifest names one.
pub(super) fn popup_document(entry: &InstalledExtension) -> Option<String> {
    read_manifest(entry).and_then(|manifest| manifest.action.and_then(|action| action.default_popup))
}

/// A tab id from a JSON value: a number, or a string that holds one.
fn tab_id_arg(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// A bookmark id from a JSON value: a number, a numeric string or `folder:N`.
fn bookmark_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// One bookmark as an extension sees it.
fn bookmark_value(bookmark: &bookmark_store::Bookmark) -> Value {
    json!({
        "id": bookmark.id.to_string(),
        "title": bookmark.title,
        "url": bookmark.url,
        "parentId": match bookmark.folder {
            Some(folder) => format!("folder:{folder}"),
            None => "1".to_string(),
        },
        "dateAdded": bookmark.added * 1000,
    })
}

/// The folder a new bookmark goes to: the bar when the call names none.
fn bookmark_parent(details: &Value) -> Option<u64> {
    match details.get("parentId").and_then(Value::as_str) {
        Some(text) if text.starts_with("folder:") => text["folder:".len()..].parse().ok(),
        _ => None,
    }
}
