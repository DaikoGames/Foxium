//! Sound preferences: one browser-wide switch and a mute list per website.
//!
//! A website is keyed by its origin (`scheme://host:port`), the same key the
//! zoom store uses. The list and the browser-wide switch live in `audio.json`
//! in the profile. Muting changes only media inside Foxium; it never changes
//! the system volume or another application.

use std::collections::BTreeSet;
use std::io;

use serde::{Deserialize, Serialize};

use super::{Loaded, Profile};

/// The origin of `url`, or `None` when the address has no website to remember.
pub fn site_key(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let mut key = format!("{}://{}", parsed.scheme(), host);
    if let Some(port) = parsed.port() {
        key.push(':');
        key.push_str(&port.to_string());
    }
    Some(key)
}

/// Saved sound preferences.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPreferences {
    /// Silence every page in Foxium.
    #[serde(default)]
    pub mute_all: bool,
    /// Origins whose pages are always muted.
    #[serde(default)]
    muted_sites: BTreeSet<String>,
}

impl AudioPreferences {
    pub fn load(profile: &Profile) -> Loaded<Self> {
        profile.load("audio.json", Self::default, |_, value| {
            serde_json::from_value(value).ok()
        })
    }

    pub fn save(&self, profile: &Profile) -> io::Result<()> {
        profile.write("audio.json", self)
    }

    /// True when the website of `url` is muted by its own saved choice.
    pub fn is_url_site_muted(&self, url: &str) -> bool {
        site_key(url).is_some_and(|site| self.muted_sites.contains(&site))
    }

    /// True when the website of `url` is muted now, by either switch.
    pub fn is_url_muted(&self, url: &str) -> bool {
        self.mute_all || self.is_url_site_muted(url)
    }

    /// Remembers the mute choice for one website. Returns whether a usable
    /// site key was given.
    pub fn set_site_muted(&mut self, site: &str, muted: bool) -> bool {
        let site = site.trim();
        if site.is_empty() {
            return false;
        }
        if muted {
            self.muted_sites.insert(site.to_string());
        } else {
            self.muted_sites.remove(site);
        }
        true
    }

    pub fn muted_site_count(&self) -> usize {
        self.muted_sites.len()
    }

    pub fn muted_sites(&self) -> &BTreeSet<String> {
        &self.muted_sites
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::scratch;

    #[test]
    fn a_site_is_scheme_host_and_port() {
        assert_eq!(
            site_key("https://example.com/a/b?c=1").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            site_key("http://127.0.0.1:8780/player.html").as_deref(),
            Some("http://127.0.0.1:8780")
        );
        assert_eq!(
            site_key("https://example.com:8443/").as_deref(),
            Some("https://example.com:8443")
        );
        assert_eq!(site_key("about:blank"), None);
        assert_eq!(site_key(""), None);
    }

    #[test]
    fn muting_one_site_leaves_another_site_audible() {
        let mut audio = AudioPreferences::default();
        assert!(audio.set_site_muted("https://example.com", true));
        assert!(audio.is_url_site_muted("https://example.com/page"));
        assert!(audio.is_url_muted("https://example.com/page"));
        assert!(!audio.is_url_site_muted("https://other.example/"));
        assert!(!audio.is_url_muted("https://other.example/"));
        assert_eq!(audio.muted_site_count(), 1);

        assert!(audio.set_site_muted("https://example.com", false));
        assert!(!audio.is_url_muted("https://example.com/page"));
        assert_eq!(audio.muted_site_count(), 0);
    }

    #[test]
    fn the_browser_switch_silences_every_site() {
        let mut audio = AudioPreferences::default();
        audio.mute_all = true;
        assert!(audio.is_url_muted("https://example.com/"));
        assert!(audio.is_url_muted("https://other.example/"));
        assert!(!audio.is_url_site_muted("https://example.com/"));
        // The per-site choice is kept while the browser is muted.
        audio.set_site_muted("https://example.com", true);
        audio.mute_all = false;
        assert!(audio.is_url_muted("https://example.com/"));
        assert!(!audio.is_url_muted("https://other.example/"));
    }

    #[test]
    fn preferences_survive_a_save_and_a_reload() {
        let root = scratch("audio");
        let profile = Profile::open(&root).expect("profile");
        let mut audio = AudioPreferences::default();
        audio.mute_all = true;
        audio.set_site_muted("https://example.com", true);
        audio.set_site_muted("http://127.0.0.1:8780", true);
        audio.save(&profile).expect("save");

        let loaded = AudioPreferences::load(&profile);
        assert!(loaded.notice.is_none());
        assert!(loaded.value.mute_all);
        assert!(loaded.value.is_url_site_muted("https://example.com/"));
        assert!(loaded.value.is_url_site_muted("http://127.0.0.1:8780/player.html"));
        assert!(!loaded.value.is_url_site_muted("https://other.example/"));
        assert_eq!(loaded.value.muted_site_count(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_damaged_file_falls_back_to_defaults_and_is_kept() {
        let root = scratch("audio-corrupt");
        let profile = Profile::open(&root).expect("profile");
        std::fs::write(profile.root().join("audio.json"), b"{not json").expect("write");
        let loaded = AudioPreferences::load(&profile);
        assert_eq!(loaded.value, AudioPreferences::default());
        assert!(loaded.notice.is_some(), "the user is told");
        let _ = std::fs::remove_dir_all(&root);
    }
}
