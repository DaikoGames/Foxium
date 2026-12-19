//! Browsing history. Local only, never sent anywhere.
//!
//! A visit is recorded only for a page that really loaded: the caller skips
//! `about:` URLs and Servo's error page. Retention is a policy, not a guess:
//! `prune` runs on every load and after every record.

use std::io;

use serde::{Deserialize, Serialize};

use super::{Loaded, Profile, now};

/// One visited page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Visit {
    pub id: u64,
    pub url: String,
    pub title: String,
    /// Unix seconds.
    pub time: u64,
}

/// Every visit in the profile, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    next_id: u64,
    pub visits: Vec<Visit>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            next_id: 1,
            visits: Vec::new(),
        }
    }
}

impl History {
    pub fn load(profile: &Profile) -> Loaded<Self> {
        profile.load("history/history.json", Self::default, |_, value| {
            serde_json::from_value(value).ok()
        })
    }

    pub fn save(&self, profile: &Profile) -> io::Result<()> {
        profile.write("history/history.json", self)
    }

    pub fn len(&self) -> usize {
        self.visits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.visits.is_empty()
    }

    /// Adds a visit at `time` and returns its id.
    pub fn record_at(&mut self, url: &str, title: &str, time: u64) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.visits.push(Visit {
            id,
            url: url.to_string(),
            title: title.trim().to_string(),
            time,
        });
        id
    }

    /// Adds a visit now.
    pub fn record(&mut self, url: &str, title: &str) -> u64 {
        self.record_at(url, title, now())
    }

    /// Every visit, newest first.
    pub fn newest_first(&self) -> impl Iterator<Item = &Visit> {
        self.visits.iter().rev()
    }

    /// Visits whose URL or title contains `query`, newest first.
    pub fn search(&self, query: &str) -> Vec<&Visit> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return self.newest_first().collect();
        }
        // Every word must appear in the URL or the title, so "rust lan" finds
        // "https://www.rust-lang.org/" even though the hyphen splits them.
        let words: Vec<String> = query
            .split_whitespace()
            .map(|word| word.to_lowercase())
            .collect();
        self.newest_first()
            .filter(|visit| {
                let haystack = format!("{} {}", visit.url, visit.title).to_lowercase();
                words.iter().all(|word| haystack.contains(word))
            })
            .collect()
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.visits.len();
        self.visits.retain(|visit| visit.id != id);
        self.visits.len() != before
    }

    /// Removes every visit. Returns how many were removed.
    pub fn clear(&mut self) -> usize {
        let removed = self.visits.len();
        self.visits.clear();
        removed
    }

    /// Applies the retention policy and returns how many visits were dropped.
    ///
    /// `days` 0 keeps everything; `max` 0 keeps every visit the age rule allows.
    pub fn prune(&mut self, days: u32, max: u32, now: u64) -> usize {
        let before = self.visits.len();

        if days > 0 {
            let oldest = now.saturating_sub(u64::from(days) * 24 * 60 * 60);
            self.visits.retain(|visit| visit.time >= oldest);
        }

        if max > 0 && self.visits.len() > max as usize {
            let drop = self.visits.len() - max as usize;
            self.visits.drain(0..drop);
        }

        before - self.visits.len()
    }
}

/// The title Servo gives its own error page. A page with this title did not
/// load, so it is never recorded as a visit.
pub const ERROR_TITLE: &str = "Error loading page";

/// Whether a finished load is a real visit.
pub fn is_visit(url: &str, title: &str) -> bool {
    let is_web = url.starts_with("http://") || url.starts_with("https://");
    is_web && !title.trim().eq_ignore_ascii_case(ERROR_TITLE)
}

#[cfg(test)]
mod tests {
    use super::super::testing::scratch;
    use super::*;

    const DAY: u64 = 24 * 60 * 60;

    #[test]
    fn a_visit_is_recorded_with_its_time() {
        let mut history = History::default();
        history.record_at("https://servo.org/", "Servo", 100);
        assert_eq!(history.len(), 1);
        assert_eq!(history.visits[0].time, 100);
        assert_eq!(history.visits[0].title, "Servo");
    }

    #[test]
    fn search_looks_at_url_and_title_newest_first() {
        let mut history = History::default();
        history.record_at("https://servo.org/", "Servo", 1);
        history.record_at("https://www.rust-lang.org/", "Rust", 2);
        history.record_at("https://doc.rust-lang.org/", "Rust docs", 3);

        assert_eq!(history.search("rust").len(), 2);
        // Two entries: "rust-lang.org" in the URL and "Rust docs" in the title
        // both match the two words.
        assert_eq!(history.search("RUST LAN").len(), 2);
        assert_eq!(history.search("servo")[0].id, 1);
        assert_eq!(history.search("")[0].time, 3, "an empty query lists all");
        assert!(history.search("nothing-matches").is_empty());
    }

    #[test]
    fn one_visit_can_be_removed_and_all_cleared() {
        let mut history = History::default();
        let first = history.record_at("https://a.example/", "A", 1);
        history.record_at("https://b.example/", "B", 2);

        assert!(history.remove(first));
        assert!(!history.remove(first));
        assert_eq!(history.len(), 1);

        assert_eq!(history.clear(), 1);
        assert!(history.is_empty());
    }

    #[test]
    fn retention_drops_old_visits_and_keeps_recent_ones() {
        let mut history = History::default();
        let now = 300 * DAY;
        history.record_at("https://old.example/", "Old", now - 200 * DAY);
        history.record_at("https://new.example/", "New", now - DAY);

        assert_eq!(history.prune(90, 0, now), 1);
        assert_eq!(history.len(), 1);
        assert_eq!(history.visits[0].url, "https://new.example/");
    }

    #[test]
    fn a_maximum_count_drops_the_oldest_entries() {
        let mut history = History::default();
        for index in 0..5 {
            history.record_at(&format!("https://{index}.example/"), "Page", index);
        }

        assert_eq!(history.prune(0, 2, 10), 3);
        assert_eq!(history.len(), 2);
        assert_eq!(history.visits[0].url, "https://3.example/");
        assert_eq!(history.visits[1].url, "https://4.example/");
    }

    #[test]
    fn a_zero_policy_keeps_everything() {
        let mut history = History::default();
        history.record_at("https://old.example/", "Old", 1);
        assert_eq!(history.prune(0, 0, 100 * DAY), 0);
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn history_persists_across_a_reopen() {
        let root = scratch("history");
        let profile = Profile::open(&root).expect("profile");

        let mut history = History::default();
        history.record_at("https://servo.org/", "Servo", 42);
        history.save(&profile).expect("save");

        let loaded = History::load(&profile);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.value, history);
        assert!(profile.path("history/history.json").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_real_web_pages_are_visits() {
        assert!(is_visit("https://servo.org/", "Servo"));
        assert!(!is_visit("about:blank", ""));
        assert!(!is_visit("https://no-such-host.invalid/", ERROR_TITLE));
        assert!(!is_visit("file:///etc/passwd", "passwd"));
    }
}
