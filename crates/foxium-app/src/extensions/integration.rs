//! G7.2: the data of the browser integration services.
//!
//! These types have no GTK and no JavaScript: the dispatcher parses a call
//! into one of them, the browser state stores it, and the window acts on it.
//! That keeps the rules in one testable place.
//!
//! - [`MenuItem`]: one `contextMenus` entry and its contexts;
//! - [`Alarm`]: one `alarms` entry and its next time;
//! - [`RegisteredScript`]: one `scripting.registerContentScripts` entry.

use serde_json::{json, Value};

use crate::extensions::manifest::{self, RunAt, ScriptWorld};

/// Most menu items one extension may create.
pub const MAX_MENU_ITEMS: usize = 100;
/// Most alarms one extension may hold.
pub const MAX_ALARMS: usize = 100;
/// Most dynamic content scripts one extension may register.
pub const MAX_REGISTERED_SCRIPTS: usize = 50;

/// The contexts a menu item can name, as both browsers spell them.
const CONTEXTS: [&str; 10] = [
    "all",
    "page",
    "frame",
    "selection",
    "link",
    "editable",
    "image",
    "video",
    "audio",
    "launcher",
];

/// Where a right-click happened, as far as the page can tell the browser.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClickTarget {
    /// The page address at the moment of the click.
    pub page_url: String,
    /// The address of the link under the pointer, when there is one.
    pub link_url: String,
    /// The address of the image, video or audio element under the pointer.
    pub src_url: String,
    /// The selected text, when the click was inside the selection.
    pub selection: String,
    /// True when the pointer was over an editable field.
    pub editable: bool,
    /// The most specific context: `link`, `image`, `selection`, `editable`
    /// or `page`.
    pub context: String,
    /// Where the click was, in page pixels. The menu is drawn there.
    pub x: f64,
    pub y: f64,
}

impl ClickTarget {
    /// Reads the answer of the page script that describes a right-click.
    pub fn from_json(value: &Value) -> Self {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(2048)
                .collect::<String>()
        };
        let mut target = Self {
            page_url: text("pageUrl"),
            link_url: text("linkUrl"),
            src_url: text("srcUrl"),
            selection: text("selection"),
            editable: value.get("editable").and_then(Value::as_bool).unwrap_or(false),
            context: String::new(),
            x: value.get("x").and_then(Value::as_f64).unwrap_or(0.0),
            y: value.get("y").and_then(Value::as_f64).unwrap_or(0.0),
        };
        target.context = if !target.link_url.is_empty() {
            "link"
        } else if !target.src_url.is_empty() {
            "image"
        } else if !target.selection.is_empty() {
            "selection"
        } else if target.editable {
            "editable"
        } else {
            "page"
        }
        .to_string();
        target
    }
}

/// One `contextMenus` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    pub id: String,
    /// The extension that created it. A menu item belongs to one extension.
    pub extension_id: String,
    pub title: String,
    /// `page`, `link`, `image`, `selection`, `editable`, … `all` means every
    /// one of them.
    pub contexts: Vec<String>,
    pub parent: Option<String>,
    pub enabled: bool,
    pub visible: bool,
    pub document_urls: Vec<String>,
    pub target_urls: Vec<String>,
}

impl MenuItem {
    /// Reads a `contextMenus.create` item. `id` is the id the caller chose or
    /// the one the browser generated, so it is always present.
    pub fn from_json(extension_id: &str, value: &Value, id: String) -> Result<Self, String> {
        let title = value
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .ok_or_else(|| "Foxium: a menu item needs a title".to_string())?
            .chars()
            .take(128)
            .collect::<String>();
        if id.is_empty() || id.len() > 64 {
            return Err("Foxium: a menu item id must be 1 to 64 characters".into());
        }
        let contexts = match value.get("contexts") {
            None | Some(Value::Null) => vec!["page".to_string()],
            Some(Value::Array(items)) => {
                let mut out = Vec::new();
                for item in items {
                    let name = item.as_str().ok_or_else(|| {
                        "Foxium: a menu context must be text".to_string()
                    })?;
                    if !CONTEXTS.contains(&name) {
                        return Err(format!(
                            "Foxium: the menu context \"{name}\" is not one Foxium knows"
                        ));
                    }
                    out.push(name.to_string());
                }
                if out.is_empty() {
                    vec!["page".to_string()]
                } else {
                    out
                }
            }
            _ => return Err("Foxium: contexts must be an array of names".into()),
        };
        let parent = match value.get("parentId") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) => Some(id.clone()),
            Some(Value::Number(number)) => Some(number.to_string()),
            _ => return Err("Foxium: a parentId must be text or a number".into()),
        };
        let document_urls = read_patterns(value, "documentUrlPatterns")?;
        let target_urls = read_patterns(value, "targetUrlPatterns")?;
        Ok(Self {
            id,
            extension_id: extension_id.to_string(),
            title,
            contexts,
            parent,
            enabled: value.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            visible: value.get("visible").and_then(Value::as_bool).unwrap_or(true),
            document_urls,
            target_urls,
        })
    }

    /// True when this item belongs in the menu of a click at `target`.
    pub fn applies(&self, target: &ClickTarget) -> bool {
        if !self.enabled || !self.visible {
            return false;
        }
        let context_ok = self.contexts.iter().any(|context| {
            context == "all" || context == &target.context || (context == "frame" && target.context == "page")
        });
        if !context_ok {
            return false;
        }
        if !self.document_urls.is_empty()
            && !manifest::matches_any(&self.document_urls, &target.page_url)
        {
            return false;
        }
        if !self.target_urls.is_empty() {
            let url = if !target.link_url.is_empty() {
                &target.link_url
            } else {
                &target.src_url
            };
            if url.is_empty() || !manifest::matches_any(&self.target_urls, url) {
                return false;
            }
        }
        true
    }

    /// The shape `contextMenus` answers with.
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "id": self.id,
            "title": self.title,
            "contexts": self.contexts,
            "enabled": self.enabled,
            "visible": self.visible,
        });
        if let Some(parent) = &self.parent {
            value["parentId"] = json!(parent);
        }
        value
    }

    /// Applies a `contextMenus.update` change to this item.
    pub fn update(&mut self, changes: &Value) -> Result<(), String> {
        if let Some(title) = changes.get("title").and_then(Value::as_str) {
            if title.trim().is_empty() {
                return Err("Foxium: a menu item title cannot be empty".into());
            }
            self.title = title.chars().take(128).collect();
        }
        for (key, field) in [("enabled", &mut self.enabled), ("visible", &mut self.visible)] {
            if let Some(value) = changes.get(key).and_then(Value::as_bool) {
                *field = value;
            }
        }
        if changes.get("contexts").is_some() {
            let mut probe = self.clone();
            probe.contexts = Vec::new();
            let updated = MenuItem::from_json(
                &self.extension_id,
                &json!({
                    "title": self.title,
                    "contexts": changes.get("contexts").cloned().unwrap_or(Value::Null),
                }),
                self.id.clone(),
            )?;
            self.contexts = updated.contexts;
        }
        Ok(())
    }
}

fn read_patterns(value: &Value, key: &str) -> Result<Vec<String>, String> {
    let Some(value) = value.get(key) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(format!("Foxium: {key} must be an array of patterns"));
    };
    let mut out = Vec::new();
    for item in items {
        let pattern = item
            .as_str()
            .ok_or_else(|| format!("Foxium: a pattern in {key} must be text"))?;
        if !manifest::valid_pattern(pattern) {
            return Err(format!("Foxium: {pattern:?} is not a valid match pattern"));
        }
        out.push(pattern.to_string());
    }
    Ok(out)
}

/// One `alarms` entry.
///
/// Alarms live in memory only, as Chrome's do: a browser restart forgets them
/// and no missed alarm is reported as fired. A repeating alarm keeps its period
/// while the browser runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Alarm {
    pub name: String,
    /// When it fires next, in milliseconds since the epoch.
    pub scheduled_time: i64,
    pub period_in_minutes: Option<f64>,
}

impl Alarm {
    /// Reads `alarms.create(name, info)`.
    pub fn new(name: &str, info: &Value, now_ms: i64) -> Result<Self, String> {
        if name.is_empty() || name.len() > 64 {
            return Err("Foxium: an alarm name must be 1 to 64 characters".into());
        }
        let when = info.get("when").and_then(Value::as_f64);
        let delay = info.get("delayInMinutes").and_then(Value::as_f64);
        let period = info.get("periodInMinutes").and_then(Value::as_f64);
        if let Some(period) = period
            && !(period > 0.0)
        {
            return Err("Foxium: periodInMinutes must be greater than zero".into());
        }
        let scheduled_time = match (when, delay) {
            (Some(when), _) => when.max(now_ms as f64 + 1.0) as i64,
            (None, Some(delay)) => {
                if !(delay > 0.0) {
                    return Err("Foxium: delayInMinutes must be greater than zero".into());
                }
                now_ms + (delay * 60_000.0).round() as i64
            }
            (None, None) => match period {
                // A period with no first time starts one period from now.
                Some(period) => now_ms + (period * 60_000.0).round() as i64,
                None => {
                    return Err(
                        "Foxium: an alarm needs when, delayInMinutes or periodInMinutes".into(),
                    );
                }
            },
        };
        Ok(Self {
            name: name.to_string(),
            scheduled_time,
            period_in_minutes: period,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "name": self.name,
            "scheduledTime": self.scheduled_time,
        });
        if let Some(period) = self.period_in_minutes {
            value["periodInMinutes"] = json!(period);
        }
        value
    }

    /// Moves a repeating alarm to its next time after `now_ms`. A one-shot
    /// alarm answers `None`: it is removed when it fires.
    pub fn next_time(&self, now_ms: i64) -> Option<i64> {
        let period = self.period_in_minutes?;
        let step = (period * 60_000.0).round() as i64;
        if step <= 0 {
            return None;
        }
        let mut next = self.scheduled_time + step;
        while next <= now_ms {
            next += step;
        }
        Some(next)
    }
}

/// One `scripting.registerContentScripts` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredScript {
    pub id: String,
    pub matches: Vec<String>,
    pub exclude_matches: Vec<String>,
    pub js: Vec<String>,
    pub css: Vec<String>,
    pub run_at: RunAt,
    pub all_frames: bool,
    /// G8 M13: ISOLATED (default) or MAIN.
    pub world: ScriptWorld,
    /// Chrome persists a registered script across restarts unless this is
    /// false. A persisted registration is written to the profile.
    pub persist_across_sessions: bool,
}

impl RegisteredScript {
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.len() <= 64)
            .ok_or_else(|| "Foxium: a registered script needs an id of 1 to 64 characters".to_string())?
            .to_string();
        let matches = string_list(value, "matches")?;
        if matches.is_empty() {
            return Err("Foxium: a registered script needs at least one match pattern".into());
        }
        for pattern in &matches {
            if !manifest::valid_pattern(pattern) {
                return Err(format!("Foxium: {pattern:?} is not a valid match pattern"));
            }
        }
        let exclude_matches = string_list(value, "excludeMatches")?;
        for pattern in &exclude_matches {
            if !manifest::valid_pattern(pattern) {
                return Err(format!("Foxium: {pattern:?} is not a valid match pattern"));
            }
        }
        let js = string_list(value, "js")?;
        let css = string_list(value, "css")?;
        if js.is_empty() && css.is_empty() {
            return Err("Foxium: a registered script needs a js or css file".into());
        }
        for path in &js {
            check_file(path, ".js", "script")?;
        }
        for path in &css {
            check_file(path, ".css", "style sheet")?;
        }
        let world = match value.get("world").and_then(Value::as_str) {
            None => ScriptWorld::Isolated,
            Some(text) => ScriptWorld::parse(text).ok_or_else(|| {
                format!(
                    "Foxium: the script world \"{text}\" is not supported; use ISOLATED or MAIN"
                )
            })?,
        };
        let run_at = match value.get("runAt").and_then(Value::as_str) {
            None => RunAt::DocumentIdle,
            Some("document_start") => RunAt::DocumentStart,
            Some("document_end") => RunAt::DocumentEnd,
            Some("document_idle") => RunAt::DocumentIdle,
            Some(other) => {
                return Err(format!("Foxium: the run stage \"{other}\" is not supported"));
            }
        };
        Ok(Self {
            id,
            matches,
            exclude_matches,
            js,
            css,
            run_at,
            all_frames: value.get("allFrames").and_then(Value::as_bool).unwrap_or(false),
            world,
            persist_across_sessions: value
                .get("persistAcrossSessions")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "matches": self.matches,
            "excludeMatches": self.exclude_matches,
            "js": self.js,
            "css": self.css,
            "runAt": match self.run_at {
                RunAt::DocumentStart => "document_start",
                RunAt::DocumentEnd => "document_end",
                RunAt::DocumentIdle => "document_idle",
            },
            "allFrames": self.all_frames,
            "persistAcrossSessions": self.persist_across_sessions,
            "world": self.world.as_str(),
        })
    }

    /// True when this registration injects at `at` on `url`.
    pub fn runs_on(&self, url: &str, at: RunAt) -> bool {
        self.run_at == at
            && manifest::matches_any(&self.matches, url)
            && !manifest::matches_any(&self.exclude_matches, url)
    }
}

fn string_list(value: &Value, key: &str) -> Result<Vec<String>, String> {
    let Some(value) = value.get(key) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(format!("Foxium: {key} must be an array"));
    };
    let mut out = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| format!("Foxium: an entry of {key} must be text"))?;
        out.push(text.to_string());
    }
    Ok(out)
}

fn check_file(path: &str, suffix: &str, what: &str) -> Result<(), String> {
    if !manifest::path_is_safe(path) || !path.ends_with(suffix) {
        return Err(format!(
            "Foxium: the {what} path {path:?} must be a relative {suffix} path"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(context: &str, page: &str) -> ClickTarget {
        ClickTarget {
            page_url: page.into(),
            context: context.into(),
            ..ClickTarget::default()
        }
    }

    #[test]
    fn a_menu_item_belongs_to_one_extension_and_its_contexts() {
        let item = MenuItem::from_json(
            "ext-a",
            &json!({
                "title": "Search this text",
                "contexts": ["selection"],
                "documentUrlPatterns": ["https://example.test/*"]
            }),
            "item-1".into(),
        )
        .expect("the item parses");
        assert_eq!(item.extension_id, "ext-a");
        assert!(!item.applies(&target("page", "https://example.test/")));
        assert!(item.applies(&target("selection", "https://example.test/a")));
        assert!(!item.applies(&target("selection", "https://other.test/a")));
        assert_eq!(item.to_json()["title"], json!("Search this text"));
        // An item without a context belongs to the page.
        let page = MenuItem::from_json("ext-a", &json!({"title": "x"}), "i".into()).unwrap();
        assert!(page.applies(&target("page", "https://example.test/")));
        assert!(!page.applies(&target("link", "https://example.test/")));
    }

    #[test]
    fn an_unknown_menu_context_is_refused() {
        let problem = MenuItem::from_json(
            "ext-a",
            &json!({"title": "x", "contexts": ["hologram"]}),
            "i".into(),
        )
        .unwrap_err();
        assert!(problem.contains("hologram"), "{problem}");
    }

    #[test]
    fn an_alarm_takes_its_first_time_from_when_or_delay() {
        let now = 1_000_000;
        let by_delay = Alarm::new("one", &json!({"delayInMinutes": 0.5}), now).unwrap();
        assert_eq!(by_delay.scheduled_time, now + 30_000);
        let by_when = Alarm::new("two", &json!({"when": now + 5_000}), now).unwrap();
        assert_eq!(by_when.scheduled_time, now + 5_000);
        // A time in the past fires at once, never in the past.
        let past = Alarm::new("three", &json!({"when": now - 5_000}), now).unwrap();
        assert_eq!(past.scheduled_time, now + 1);
        assert!(Alarm::new("four", &json!({}), now).is_err());
        assert!(Alarm::new("five", &json!({"delayInMinutes": 0}), now).is_err());
    }

    #[test]
    fn a_repeating_alarm_moves_to_its_next_time() {
        let alarm = Alarm::new(
            "repeat",
            &json!({"delayInMinutes": 1, "periodInMinutes": 2}),
            0,
        )
        .unwrap();
        assert_eq!(alarm.scheduled_time, 60_000);
        let next = alarm.next_time(60_000).unwrap();
        assert_eq!(next, 180_000);
        // A late wake-up skips the times that are already past.
        assert_eq!(alarm.next_time(400_000).unwrap(), 420_000);
        // A one-shot alarm has no next time.
        let one = Alarm::new("once", &json!({"delayInMinutes": 1}), 0).unwrap();
        assert_eq!(one.next_time(0), None);
    }

    #[test]
    fn a_registered_script_names_its_files_and_stage() {
        let script = RegisteredScript::from_json(&json!({
            "id": "dynamic",
            "matches": ["https://example.test/*"],
            "excludeMatches": ["https://example.test/admin/*"],
            "js": ["content.js"],
            "css": ["style.css"],
            "runAt": "document_start"
        }))
        .expect("the script parses");
        assert_eq!(script.run_at, RunAt::DocumentStart);
        assert!(!script.all_frames);
        assert_eq!(script.world, ScriptWorld::Isolated);
        assert!(script.persist_across_sessions);
        assert!(script.runs_on("https://example.test/a", RunAt::DocumentStart));
        assert!(!script.runs_on("https://example.test/admin/b", RunAt::DocumentStart));
        assert!(!script.runs_on("https://example.test/a", RunAt::DocumentEnd));
        assert!(script.to_json()["world"].as_str() == Some("ISOLATED"));
        let main = RegisteredScript::from_json(&json!({
            "id": "main",
            "matches": ["https://example.test/*"],
            "js": ["page.js"],
            "world": "MAIN",
            "allFrames": true
        }))
        .expect("a MAIN world registration parses");
        assert_eq!(main.world, ScriptWorld::Main);
        assert!(main.all_frames);
        assert_eq!(main.to_json()["world"], json!("MAIN"));
    }

    #[test]
    fn an_unreadable_registration_is_refused() {
        for value in [
            json!({"matches": ["https://example.test/*"], "js": ["a.js"]}),
            json!({"id": "x", "matches": [], "js": ["a.js"]}),
            json!({"id": "x", "matches": ["not a pattern"], "js": ["a.js"]}),
            json!({"id": "x", "matches": ["https://example.test/*"], "js": ["../a.js"]}),
            json!({"id": "x", "matches": ["https://example.test/*"], "js": ["a.js"], "world": "DENO"}),
        ] {
            assert!(
                RegisteredScript::from_json(&value).is_err(),
                "{value} must be refused"
            );
        }
    }

    #[test]
    fn the_page_names_the_most_specific_context() {
        assert_eq!(ClickTarget::from_json(&json!({"linkUrl": "https://a.test/"})) .context, "link");
        assert_eq!(ClickTarget::from_json(&json!({"srcUrl": "https://a.test/x.png"})).context, "image");
        assert_eq!(ClickTarget::from_json(&json!({"selection": "text"})).context, "selection");
        assert_eq!(ClickTarget::from_json(&json!({"editable": true})).context, "editable");
        assert_eq!(ClickTarget::from_json(&json!({})).context, "page");
    }
}
