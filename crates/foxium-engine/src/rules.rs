//! G7.2: the address rules the engine applies before a network load.
//!
//! Two callers use this list:
//!
//! - the Developer tools Network view, which blocks one address on purpose;
//! - the extension `declarativeNetRequest` service, which turns its rules into
//!   entries here.
//!
//! A rule is a line of text, so the whole list travels in one `Block` message
//! and no request needs a round trip to the app. The format is
//!
//! ```text
//! <action> TAB <kind> TAB <value> TAB <types>
//! ```
//!
//! `action` is `b` (block) or `a` (allow). `kind` is `sub` (substring of the
//! lowercase address), `domain` (the host or one of its subdomains), `glob`
//! (`*` matches any run of characters) or `exact` (the whole lowercase
//! address). `types` is a comma separated list of resource names, empty for
//! every type.
//!
//! The first matching rule decides. The app sorts the rules by priority before
//! it sends them, so a higher priority rule that allows an address wins over a
//! lower priority rule that blocks it. This is the `declarativeNetRequest`
//! order, made explicit in one place.

/// What a matching rule does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Block,
    Allow,
}

/// How a rule recognises an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Matcher {
    /// The lowercase address contains this text.
    Substring(String),
    /// The host is this domain or a subdomain of it.
    Domain(String),
    /// The whole lowercase address matches this glob (`*` is any run).
    Glob(String),
    /// The whole lowercase address is this text.
    Exact(String),
}

/// One parsed rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub action: Action,
    pub matcher: Matcher,
    /// Resource names the rule applies to: `script`, `image`, … Empty for all.
    pub types: Vec<String>,
}

impl Rule {
    pub fn encode(&self) -> String {
        let action = match self.action {
            Action::Block => "b",
            Action::Allow => "a",
        };
        let (kind, value) = match &self.matcher {
            Matcher::Substring(value) => ("sub", value.clone()),
            Matcher::Domain(value) => ("domain", value.clone()),
            Matcher::Glob(value) => ("glob", value.clone()),
            Matcher::Exact(value) => ("exact", value.clone()),
        };
        // A tab or a newline would break the line, so it is replaced. An
        // address never contains either, and the app refuses such a filter.
        let value = value.replace(['\t', '\n', '\r'], " ");
        format!("{action}\t{kind}\t{value}\t{}", self.types.join(","))
    }

    /// Parses one encoded line. `None` for a line this build cannot read.
    pub fn decode(text: &str) -> Option<Self> {
        let mut parts = text.splitn(4, '\t');
        let action = match parts.next()? {
            "b" => Action::Block,
            "a" => Action::Allow,
            _ => return None,
        };
        let kind = parts.next()?;
        let value = parts.next()?.to_lowercase();
        let types = parts
            .next()
            .unwrap_or_default()
            .split(',')
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
        let matcher = match kind {
            "sub" => Matcher::Substring(value),
            "domain" => Matcher::Domain(value),
            "glob" => Matcher::Glob(value),
            "exact" => Matcher::Exact(value),
            _ => return None,
        };
        Some(Self {
            action,
            matcher,
            types,
        })
    }

    /// True when this rule applies to `url` and to a load of `kind`.
    ///
    /// `url` is already lowercase; `host` is the lowercase host of the address.
    pub fn matches(&self, url: &str, host: &str, kind: &str) -> bool {
        if !self.types.is_empty() && !self.types.iter().any(|name| name == kind) {
            return false;
        }
        match &self.matcher {
            Matcher::Substring(text) => url.contains(text.as_str()),
            Matcher::Domain(domain) => {
                !host.is_empty()
                    && (host == domain || host.ends_with(&format!(".{domain}")))
            }
            Matcher::Glob(pattern) => glob_matches(pattern, url),
            Matcher::Exact(text) => url == text,
        }
    }
}

/// One ordered list of rules. The first matching rule decides.
#[derive(Clone, Debug, Default)]
pub struct RuleList {
    rules: Vec<Rule>,
}

impl RuleList {
    /// Parses the lines the app sent. A line it cannot read is dropped: one
    /// bad rule must not stop every other rule.
    pub fn parse(encoded: &[String]) -> Self {
        Self {
            rules: encoded.iter().filter_map(|line| Rule::decode(line)).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// True when a load of `url` must be cancelled. An allowing rule that
    /// comes first stops the search, so a rule that allows wins.
    pub fn blocks(&self, url: &str, kind: &str) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let lower = url.to_lowercase();
        let host = url::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(|host| host.to_ascii_lowercase()))
            .unwrap_or_default();
        for rule in &self.rules {
            if rule.matches(&lower, &host, kind) {
                return rule.action == Action::Block;
            }
        }
        false
    }
}

/// Glob match where `*` matches any run of characters, including `/`.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut resume) = (None, 0usize);
    while t < text.len() {
        if p < pattern.len() && pattern[p] == text[t] {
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

    fn list(lines: &[&str]) -> RuleList {
        RuleList::parse(&lines.iter().map(|line| line.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_substring_rule_blocks_only_its_addresses() {
        let rules = list(&["b\tsub\ttracker.test/ads\t"]);
        assert!(rules.blocks("https://tracker.test/ads/banner.js", "script"));
        assert!(!rules.blocks("https://example.test/", "document"));
        assert!(!rules.blocks("https://example.test/ads", "document"));
    }

    #[test]
    fn a_domain_rule_matches_the_domain_and_its_subdomains() {
        let rules = list(&["b\tdomain\texample.test\t"]);
        assert!(rules.blocks("https://example.test/page", "document"));
        assert!(rules.blocks("https://a.b.example.test/x.js", "script"));
        assert!(!rules.blocks("https://notexample.test/", "document"));
    }

    #[test]
    fn a_glob_rule_matches_one_pattern_and_no_neighbour() {
        let rules = list(&["b\tglob\t*://*.test/ads/*\t"]);
        assert!(rules.blocks("https://cdn.test/ads/a.png", "image"));
        assert!(!rules.blocks("https://cdn.test/notads/a.png", "image"));
    }

    #[test]
    fn a_resource_type_limits_a_rule() {
        let rules = list(&["b\tsub\tpixel\timage"]);
        assert!(rules.blocks("https://a.test/pixel.gif", "image"));
        assert!(!rules.blocks("https://a.test/pixel.html", "document"));
    }

    #[test]
    fn the_first_matching_rule_decides() {
        // An allowing rule in front of a blocking rule wins, which is how a
        // higher priority `allow` beats a lower priority `block`.
        let rules = list(&[
            "a\tdomain\texample.test\t",
            "b\tsub\texample.test\t",
            "b\tsub\tother.test\t",
        ]);
        assert!(!rules.blocks("https://example.test/", "document"));
        assert!(rules.blocks("https://other.test/", "document"));
    }

    #[test]
    fn a_rule_line_round_trips() {
        let rule = Rule {
            action: Action::Block,
            matcher: Matcher::Domain("tracker.test".into()),
            types: vec!["script".into(), "image".into()],
        };
        assert_eq!(Rule::decode(&rule.encode()), Some(rule));
        // A bad line is dropped, not a reason to refuse the list.
        assert_eq!(Rule::decode("x\t?"), None);
        assert_eq!(
            RuleList::parse(&["x\t?".to_string(), "b\tsub\tads\t".to_string()]).len(),
            1
        );
    }

    #[test]
    fn an_empty_list_blocks_nothing() {
        let rules = list(&[]);
        assert!(rules.is_empty());
        assert!(!rules.blocks("https://example.test/", "document"));
    }
}
