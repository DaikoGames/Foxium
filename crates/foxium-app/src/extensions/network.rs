//! G7.2: the extension network rule service.
//!
//! This module owns the rules of `declarativeNetRequest` and turns them into
//! the ordered list the engine applies before a load. It is deliberately
//! separate from GTK and from the extension JavaScript dispatcher: a rule is
//! evaluated in the engine's request path, not in a page.
//!
//! What is real here:
//!
//! - `block` and `allow` rules, with priority ordering;
//! - the `urlFilter` subset below, and `resourceTypes`;
//! - dynamic, session and static rules (a manifest `rule_resources` file);
//! - ownership: a rule belongs to one extension, and a removed or disabled
//!   extension takes its rules with it.
//!
//! What is not here, and answers with a clear error instead of a pretend
//! success:
//!
//! - `redirect`, `upgradeScheme` and `modifyHeaders` actions;
//! - `regexFilter`;
//! - `domains`, `initiatorDomains`, `excludedDomains`, `requestMethods`,
//!   `domainType` and `tabIds` conditions.
//!
//! ## The `urlFilter` subset
//!
//! Chromium's filter language is large. Foxium reads the parts that real rule
//! lists use most:
//!
//! - `||example.com^` → the domain and its subdomains;
//! - `|https://example.com/ads|` → the exact address;
//! - `|https://` → an address that starts with that text;
//! - `ads.js|` → an address that ends with that text;
//! - `*` any run of characters, `^` a separator (treated as `*`);
//! - anything else is a substring of the address.
//!
//! The match is on the lowercase address, as in Chromium unless
//! `isUrlFilterCaseSensitive` asks otherwise; that flag is refused, so a rule
//! never behaves differently from the one the extension wrote.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::extensions::manifest;

/// Largest number of rules one extension may hold in one rule set.
pub const MAX_RULES_PER_EXTENSION: usize = 1000;
/// Largest number of rules the engine receives in one list.
pub const MAX_RULES_TOTAL: usize = 480;
/// Longest `urlFilter` this build reads.
pub const MAX_URL_FILTER: usize = 512;

/// What a rule does when it matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Block,
    Allow,
}

/// How a rule recognises an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Matcher {
    Substring(String),
    Domain(String),
    Glob(String),
    Exact(String),
}

/// One rule, with the JSON the extension sent, so `getDynamicRules` gives the
/// rule back as written.
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub id: u32,
    pub priority: u32,
    pub action: Action,
    pub matcher: Matcher,
    /// The Chrome resource names the rule applies to; empty for every type.
    pub resource_types: Vec<String>,
    /// The extension that owns the rule.
    pub owner: String,
    /// The rule as the extension wrote it.
    pub original: Value,
}

/// The rule sets of every extension.
#[derive(Default)]
pub struct NetworkRules {
    dynamic: BTreeMap<String, Vec<Rule>>,
    session: BTreeMap<String, Vec<Rule>>,
    static_rules: BTreeMap<String, Vec<Rule>>,
}

impl NetworkRules {
    /// Adds and removes rules of the dynamic set. The rules that stay keep
    /// their id; an added id that already exists is refused, as in Chrome.
    pub fn update_dynamic(
        &mut self,
        owner: &str,
        add: &Value,
        remove: &Value,
    ) -> Result<(), String> {
        let current = self.dynamic.get(owner).cloned().unwrap_or_default();
        let next = update_set(owner, current, add, remove)?;
        self.dynamic.insert(owner.to_string(), next);
        Ok(())
    }

    pub fn update_session(
        &mut self,
        owner: &str,
        add: &Value,
        remove: &Value,
    ) -> Result<(), String> {
        let current = self.session.get(owner).cloned().unwrap_or_default();
        let next = update_set(owner, current, add, remove)?;
        self.session.insert(owner.to_string(), next);
        Ok(())
    }

    /// Fills the dynamic set of one extension from the rules it saved in the
    /// profile. A rule that no longer parses is dropped, so one bad entry does
    /// not stop the others.
    pub fn load_dynamic(&mut self, owner: &str, items: &[Value]) {
        let mut rules = Vec::new();
        for item in items {
            if rules.len() >= MAX_RULES_PER_EXTENSION {
                break;
            }
            if let Ok(rule) = Rule::from_json(owner, item) {
                if !rules.iter().any(|known: &Rule| known.id == rule.id) {
                    rules.push(rule);
                }
            }
        }
        self.dynamic.insert(owner.to_string(), rules);
    }

    pub fn dynamic(&self, owner: &str) -> Vec<Value> {
        self.dynamic
            .get(owner)
            .map(|rules| rules.iter().map(|rule| rule.original.clone()).collect())
            .unwrap_or_default()
    }

    pub fn session(&self, owner: &str) -> Vec<Value> {
        self.session
            .get(owner)
            .map(|rules| rules.iter().map(|rule| rule.original.clone()).collect())
            .unwrap_or_default()
    }

    pub fn dynamic_rule_count(&self, owner: &str) -> usize {
        self.dynamic.get(owner).map(Vec::len).unwrap_or(0)
    }

    /// Replaces the static rules of one extension, read from its manifest.
    pub fn set_static(&mut self, owner: &str, rules: Vec<Rule>) {
        if rules.is_empty() {
            self.static_rules.remove(owner);
        } else {
            self.static_rules.insert(owner.to_string(), rules);
        }
    }

    pub fn static_rule_count(&self, owner: &str) -> usize {
        self.static_rules.get(owner).map(Vec::len).unwrap_or(0)
    }

    /// Drops every rule of an extension: its dynamic and session rules and its
    /// static rule sets. A disabled or removed extension leaves no rule behind.
    pub fn remove_owner(&mut self, owner: &str) {
        self.dynamic.remove(owner);
        self.session.remove(owner);
        self.static_rules.remove(owner);
    }

    /// Every rule of every set, in the order the engine applies them: highest
    /// priority first, then the lowest id, so the order is always the same.
    ///
    /// The list is capped: the engine cannot take an endless list. A cap that
    /// drops rules is reported by [`Self::compile`]'s caller, never hidden.
    pub fn compile(&self) -> Vec<String> {
        let mut all: Vec<&Rule> = Vec::new();
        for rules in self
            .dynamic
            .values()
            .chain(self.session.values())
            .chain(self.static_rules.values())
        {
            all.extend(rules.iter());
        }
        all.sort_by(|left, right| {
            right
                .priority
                .cmp(&left.priority)
                .then(left.id.cmp(&right.id))
                .then(left.owner.cmp(&right.owner))
        });
        all.truncate(MAX_RULES_TOTAL);
        all.iter().map(|rule| encode(rule)).collect()
    }

    /// The number of rules that were loaded but did not fit the engine list.
    pub fn dropped(&self) -> usize {
        let total: usize = self
            .dynamic
            .values()
            .chain(self.session.values())
            .chain(self.static_rules.values())
            .map(Vec::len)
            .sum();
        total.saturating_sub(MAX_RULES_TOTAL)
    }
}

/// Applies one `update*Rules` call to a rule set.
fn update_set(owner: &str, current: Vec<Rule>, add: &Value, remove: &Value) -> Result<Vec<Rule>, String> {
    let remove_ids: Vec<u32> = match remove {
        Value::Null => Vec::new(),
        Value::Array(list) => list
            .iter()
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|id| u32::try_from(id).ok())
                    .ok_or_else(|| "Foxium: a rule id must be a positive number".to_string())
            })
            .collect::<Result<_, _>>()?,
        _ => return Err("Foxium: removeRuleIds must be an array".into()),
    };
    let mut next: Vec<Rule> = current
        .into_iter()
        .filter(|rule| !remove_ids.contains(&rule.id))
        .collect();
    if let Value::Null = add {
        return Ok(next);
    }
    let Value::Array(items) = add else {
        return Err("Foxium: addRules must be an array of rules".into());
    };
    let mut added = 0usize;
    for item in items {
        let rule = Rule::from_json(owner, item)?;
        if next.iter().any(|existing| existing.id == rule.id) {
            return Err(format!("Foxium: rule {} already exists", rule.id));
        }
        next.push(rule);
        added += 1;
        if next.len() > MAX_RULES_PER_EXTENSION {
            return Err(format!(
                "Foxium: an extension may hold at most {MAX_RULES_PER_EXTENSION} network rules"
            ));
        }
    }
    let _ = added;
    Ok(next)
}

impl Rule {
    /// Reads one rule of a `declarativeNetRequest` call. A part this build
    /// cannot honour is an error that names it, so an extension never thinks a
    /// rule works when it does not.
    pub fn from_json(owner: &str, value: &Value) -> Result<Self, String> {
        let id = value
            .get("id")
            .and_then(Value::as_u64)
            .filter(|id| *id >= 1 && *id <= u64::from(u32::MAX))
            .ok_or_else(|| "Foxium: a network rule needs an id of 1 or more".to_string())?
            as u32;
        let priority = value
            .get("priority")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(1, 1_000_000) as u32;
        let action_value = value
            .get("action")
            .ok_or_else(|| "Foxium: a network rule needs an action".to_string())?;
        let action_name = action_value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "Foxium: a network rule action needs a type".to_string())?;
        let action = match action_name {
            "block" => Action::Block,
            "allow" => Action::Allow,
            other => {
                return Err(format!(
                    "Foxium: the network rule action \"{other}\" is not supported; only block and allow are"
                ));
            }
        };
        let condition = value
            .get("condition")
            .ok_or_else(|| "Foxium: a network rule needs a condition".to_string())?;
        check_condition(condition)?;
        let types = read_types(condition)?;
        let matcher = if let Some(filter) = condition.get("urlFilter") {
            let filter = filter
                .as_str()
                .ok_or_else(|| "Foxium: condition.urlFilter must be text".to_string())?;
            matcher_from_filter(filter)?
        } else if let Some(regex) = condition.get("regexFilter") {
            let _ = regex;
            return Err("Foxium: condition.regexFilter is not supported; use urlFilter".into());
        } else {
            // No filter means every address, as in Chrome.
            Matcher::Glob("*".into())
        };
        Ok(Self {
            id,
            priority,
            action,
            matcher,
            resource_types: types,
            owner: owner.to_string(),
            original: bounded_rule(value),
        })
    }
}

/// Refuses every condition field this build does not evaluate. A field that
/// narrows a rule and is ignored would make the rule broader than the
/// extension wrote.
fn check_condition(condition: &Value) -> Result<(), String> {
    const SUPPORTED: [&str; 4] = [
        "urlFilter",
        "regexFilter",
        "resourceTypes",
        "isUrlFilterCaseSensitive",
    ];
    let Some(object) = condition.as_object() else {
        return Err("Foxium: a network rule condition must be an object".into());
    };
    for (key, value) in object {
        if !SUPPORTED.contains(&key.as_str()) {
            return Err(format!(
                "Foxium: the network rule condition \"{key}\" is not supported"
            ));
        }
        if key == "isUrlFilterCaseSensitive" && value.as_bool() != Some(false) {
            return Err(
                "Foxium: a case sensitive urlFilter is not supported; rules match lower case".into(),
            );
        }
    }
    Ok(())
}

/// The Chrome resource names a rule applies to. An unknown name is refused:
/// a rule that silently applies to nothing would look like a working rule.
fn read_types(condition: &Value) -> Result<Vec<String>, String> {
    const KNOWN: [&str; 14] = [
        "main_frame",
        "sub_frame",
        "stylesheet",
        "script",
        "image",
        "font",
        "object",
        "xmlhttprequest",
        "ping",
        "csp_report",
        "media",
        "websocket",
        "webtransport",
        "other",
    ];
    let Some(value) = condition.get("resourceTypes") else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err("Foxium: condition.resourceTypes must be an array".into());
    };
    let mut out = Vec::new();
    for item in items {
        let name = item
            .as_str()
            .ok_or_else(|| "Foxium: a resource type must be text".to_string())?;
        if !KNOWN.contains(&name) {
            return Err(format!(
                "Foxium: the resource type \"{name}\" is not one Foxium knows"
            ));
        }
        out.push(name.to_string());
    }
    Ok(out)
}

/// Turns a Chromium `urlFilter` into a matcher. See the module documentation
/// for the subset.
pub fn matcher_from_filter(filter: &str) -> Result<Matcher, String> {
    let filter = filter.trim();
    if filter.len() > MAX_URL_FILTER {
        return Err(format!(
            "Foxium: a urlFilter is limited to {MAX_URL_FILTER} characters"
        ));
    }
    if filter.contains(['\t', '\n', '\r']) {
        return Err("Foxium: a urlFilter cannot contain a tab or a newline".into());
    }
    if filter.is_empty() {
        return Ok(Matcher::Glob("*".into()));
    }
    let lower = filter.to_lowercase();

    // `||example.com^` and `||example.com/path`: the domain anchor.
    if let Some(rest) = lower.strip_prefix("||") {
        let end = rest.find(['^', '/']).unwrap_or(rest.len());
        let host = &rest[..end];
        let after = &rest[end..];
        if !host.is_empty() && host_valid(host) {
            if after.is_empty() || after == "^" {
                return Ok(Matcher::Domain(host.to_string()));
            }
            let path = after.replace('^', "*");
            let mut pattern = format!("*://{host}{path}");
            if !pattern.ends_with('|') {
                pattern.push('*');
            }
            return Ok(Matcher::Glob(pattern.trim_end_matches('|').to_string()));
        }
    }

    let start_anchored = lower.starts_with('|');
    let end_anchored = lower.ends_with('|');
    let mut text = lower.trim_matches('|').to_string();
    text = text.replace('^', "*");
    if start_anchored && end_anchored && !text.contains('*') {
        return Ok(Matcher::Exact(text));
    }
    if text.contains('*') || start_anchored || end_anchored {
        let mut pattern = String::new();
        if !start_anchored {
            pattern.push('*');
        }
        pattern.push_str(&text);
        if !end_anchored {
            pattern.push('*');
        }
        return Ok(Matcher::Glob(pattern));
    }
    Ok(Matcher::Substring(text))
}

/// A domain anchor only accepts a host name, never a bare `*` or a path.
fn host_valid(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && host
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | ':'))
}

/// The encoded line the engine reads.
fn encode(rule: &Rule) -> String {
    let action = match rule.action {
        Action::Block => "b",
        Action::Allow => "a",
    };
    let (kind, value) = match &rule.matcher {
        Matcher::Substring(value) => ("sub", value.clone()),
        Matcher::Domain(value) => ("domain", value.clone()),
        Matcher::Glob(value) => ("glob", value.clone()),
        Matcher::Exact(value) => ("exact", value.clone()),
    };
    let types = engine_types(&rule.resource_types).join(",");
    format!("{action}\t{kind}\t{}\t{types}", value.replace(['\t', '\n'], " "))
}

/// Chrome resource names in Servo's destination names, which is what the
/// engine reports for one load. One Chrome type can cover two destinations
/// (`media` is a video, an audio element or a track), so it expands.
pub fn engine_types(chrome_types: &[String]) -> Vec<String> {
    let mut out: Vec<&str> = Vec::new();
    if chrome_types.is_empty() {
        return Vec::new();
    }
    for name in chrome_types {
        let mapped: &[&str] = match name.as_str() {
            "main_frame" => &["document"],
            "sub_frame" => &["iframe", "frame"],
            "stylesheet" => &["style"],
            "script" => &["script"],
            "image" => &["image"],
            "font" => &["font"],
            "object" => &["object", "embed"],
            "xmlhttprequest" => &["none", "json", "text"],
            "csp_report" => &["report"],
            "media" => &["video", "audio", "track"],
            "websocket" | "webtransport" | "ping" => &["none"],
            _ => &["none", "manifest"],
        };
        for kind in mapped {
            if !out.contains(kind) {
                out.push(kind);
            }
        }
    }
    out.into_iter().map(str::to_string).collect()
}

/// The Chrome resource name of a Servo destination, in the spelling the
/// `webRequest` event uses. Chrome names are the ones an extension reads.
pub fn chrome_type(destination: &str) -> &'static str {
    match destination.to_ascii_lowercase().as_str() {
        "document" => "main_frame",
        "iframe" | "frame" => "sub_frame",
        "style" => "stylesheet",
        "script" => "script",
        "image" => "image",
        "font" => "font",
        "object" | "embed" => "object",
        "video" | "audio" | "track" => "media",
        "report" => "csp_report",
        "manifest" => "other",
        // Servo reports no destination for a fetch, an XHR or a ping.
        _ => "xmlhttprequest",
    }
}

/// One rule, bounded, so a huge `original` cannot fill the profile.
fn bounded_rule(value: &Value) -> Value {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".into());
    if text.len() <= 4096 {
        return value.clone();
    }
    json!({ "id": value.get("id").cloned().unwrap_or(Value::Null) })
}

/// Reads the static rule resources of one installed extension.
///
/// A resource file that cannot be read is reported; the extension keeps its
/// other rule sets, so one broken file does not take the extension down.
pub fn static_rules_of(directory: &std::path::Path, owner: &str) -> (Vec<Rule>, Vec<String>) {
    let manifest = match manifest::read_from(directory) {
        Ok(manifest) => manifest,
        Err(error) => return (Vec::new(), vec![format!("its network rule sets cannot be read: {error}")]),
    };
    let Some(request) = manifest.declarative_net_request else {
        return (Vec::new(), Vec::new());
    };
    let mut rules = Vec::new();
    let mut problems = Vec::new();
    for resource in request.rule_resources {
        if !resource.enabled {
            continue;
        }
        if !manifest::path_is_safe(&resource.path) || !resource.path.ends_with(".json") {
            problems.push(format!(
                "the rule file {} is not a relative .json path",
                resource.path
            ));
            continue;
        }
        let path = directory.join(&resource.path);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) if text.len() <= 1024 * 1024 => text,
            Ok(_) => {
                problems.push(format!("the rule file {} is larger than 1 MB", resource.path));
                continue;
            }
            Err(error) => {
                problems.push(format!("the rule file {} cannot be read: {error}", resource.path));
                continue;
            }
        };
        let parsed: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                problems.push(format!("the rule file {} is not valid JSON: {error}", resource.path));
                continue;
            }
        };
        let Some(items) = parsed.as_array() else {
            problems.push(format!("the rule file {} is not an array of rules", resource.path));
            continue;
        };
        for item in items {
            match Rule::from_json(owner, item) {
                Ok(rule) => rules.push(rule),
                Err(problem) => problems.push(format!("{}: {problem}", resource.path)),
            }
            if rules.len() >= MAX_RULES_PER_EXTENSION {
                problems.push("only the first network rules of the extension are used".into());
                break;
            }
        }
    }
    (rules, problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: u32, priority: u32, filter: &str, action: &str) -> Value {
        json!({
            "id": id,
            "priority": priority,
            "action": { "type": action },
            "condition": { "urlFilter": filter }
        })
    }

    #[test]
    fn a_domain_anchor_matches_the_domain_and_its_subdomains_only() {
        assert_eq!(
            matcher_from_filter("||tracker.test^").unwrap(),
            Matcher::Domain("tracker.test".into())
        );
        assert_eq!(
            matcher_from_filter("||tracker.test").unwrap(),
            Matcher::Domain("tracker.test".into())
        );
        assert_eq!(
            matcher_from_filter("ads.js").unwrap(),
            Matcher::Substring("ads.js".into())
        );
        assert_eq!(
            matcher_from_filter("|https://example.test/ads|").unwrap(),
            Matcher::Exact("https://example.test/ads".into())
        );
        assert_eq!(
            matcher_from_filter("|https://example.test").unwrap(),
            Matcher::Glob("https://example.test*".into())
        );
        assert_eq!(
            matcher_from_filter("banner^").unwrap(),
            Matcher::Glob("*banner**".into())
        );
    }

    #[test]
    fn a_rule_that_uses_redirect_is_refused_with_its_name() {
        let value = json!({
            "id": 4,
            "action": { "type": "redirect", "redirect": { "url": "https://example.test/" } },
            "condition": { "urlFilter": "ads" }
        });
        let problem = Rule::from_json("owner", &value).unwrap_err();
        assert!(problem.contains("redirect"), "{problem}");
    }

    #[test]
    fn an_unsupported_condition_field_is_refused_not_ignored() {
        let value = json!({
            "id": 5,
            "action": { "type": "block" },
            "condition": { "urlFilter": "ads", "domains": ["example.test"] }
        });
        let problem = Rule::from_json("owner", &value).unwrap_err();
        assert!(problem.contains("domains"), "{problem}");
    }

    #[test]
    fn rules_are_ordered_by_priority_then_id() {
        let mut rules = NetworkRules::default();
        rules
            .update_dynamic(
                "a",
                &json!([rule(2, 1, "one", "block"), rule(1, 5, "two", "block")]),
                &Value::Null,
            )
            .unwrap();
        rules
            .update_dynamic("b", &json!([rule(1, 5, "three", "allow")]), &Value::Null)
            .unwrap();
        let encoded = rules.compile();
        assert_eq!(encoded.len(), 3);
        // Priority 5 first, then the owner breaks the tie of two rule 1s.
        assert!(encoded[0].contains("two"), "{encoded:?}");
        assert!(encoded[1].contains("three"), "{encoded:?}");
        assert!(encoded[2].contains("one"), "{encoded:?}");
    }

    #[test]
    fn an_add_and_a_remove_change_one_set() {
        let mut rules = NetworkRules::default();
        rules
            .update_dynamic(
                "a",
                &json!([rule(1, 1, "ads", "block"), rule(2, 1, "track", "block")]),
                &Value::Null,
            )
            .unwrap();
        assert_eq!(rules.dynamic("a").len(), 2);
        rules
            .update_dynamic("a", &json!([]), &json!([1]))
            .unwrap();
        let left = rules.dynamic("a");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["id"], json!(2));
        // A second rule with the same id is refused, as in Chrome.
        let problem = rules
            .update_dynamic("a", &json!([rule(2, 1, "x", "block")]), &Value::Null)
            .unwrap_err();
        assert!(problem.contains("already exists"), "{problem}");
    }

    #[test]
    fn a_removed_extension_takes_every_rule_with_it() {
        let mut rules = NetworkRules::default();
        rules
            .update_dynamic("a", &json!([rule(1, 1, "ads", "block")]), &Value::Null)
            .unwrap();
        rules
            .update_session("a", &json!([rule(2, 1, "ads", "allow")]), &Value::Null)
            .unwrap();
        assert!(!rules.compile().is_empty());
        rules.remove_owner("a");
        assert!(rules.compile().is_empty());
        assert!(rules.dynamic("a").is_empty());
    }

    #[test]
    fn resource_types_reach_the_engine_in_servo_names() {
        let value = json!({
            "id": 9,
            "action": { "type": "block" },
            "condition": { "urlFilter": "pixel", "resourceTypes": ["image", "media"] }
        });
        let parsed = Rule::from_json("owner", &value).unwrap();
        let encoded = encode(&parsed);
        assert!(encoded.ends_with("image,video,audio,track"), "{encoded}");
        assert_eq!(engine_types(&["image".into()]), vec!["image".to_string()]);
    }
}
