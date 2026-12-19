//! Page zoom per website.
//!
//! One factor per origin (`scheme://host:port`), so every page of a site opens
//! at the zoom the user chose for it. A tab without a saved factor starts at
//! 100 %. The factors live in `zoom.json` in the profile.

use std::collections::BTreeMap;
use std::io;

use serde::{Deserialize, Serialize};

use super::{Loaded, Profile};

/// Zoom factors this build accepts, as fractions of 100 %.
pub const MIN_FACTOR: f32 = 0.25;
pub const MAX_FACTOR: f32 = 5.0;

/// The origin of `url`, which is the key of a zoom factor.
///
/// Returns `None` for a URL without a host (`about:blank`, a data URL), because
/// those have no site to remember.
pub fn origin_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let mut origin = format!("{}://{}", parsed.scheme(), host);
    if let Some(port) = parsed.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Some(origin)
}

/// Every saved factor, by origin.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Zoom {
    #[serde(default)]
    factors: BTreeMap<String, f32>,
}

impl Zoom {
    pub fn load(profile: &Profile) -> Loaded<Self> {
        profile.load("zoom.json", Self::default, |_, value| {
            serde_json::from_value(value).ok()
        })
    }

    pub fn save(&self, profile: &Profile) -> io::Result<()> {
        profile.write("zoom.json", self)
    }

    /// The saved factor for `origin`, if one was saved and it is usable.
    pub fn factor(&self, origin: &str) -> Option<f32> {
        self.factors
            .get(origin)
            .copied()
            .filter(|factor| factor.is_finite() && (MIN_FACTOR..=MAX_FACTOR).contains(factor))
    }

    /// Saves `factor` for `origin`. 100 % is not stored: it is the default.
    pub fn set(&mut self, origin: &str, factor: f32) {
        if !factor.is_finite() {
            return;
        }
        if (factor - 1.0).abs() < 0.001 {
            self.factors.remove(origin);
        } else {
            self.factors.insert(origin.to_string(), factor);
        }
    }

    pub fn len(&self) -> usize {
        self.factors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.factors.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::scratch;

    #[test]
    fn an_origin_is_scheme_host_and_port() {
        assert_eq!(
            origin_of("https://example.com/a/b?c=1").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            origin_of("http://127.0.0.1:8780/resize.html").as_deref(),
            Some("http://127.0.0.1:8780")
        );
        assert_eq!(
            origin_of("https://example.com:8443/").as_deref(),
            Some("https://example.com:8443")
        );
        assert_eq!(origin_of("about:blank"), None);
        assert_eq!(origin_of(""), None);
    }

    #[test]
    fn a_hundred_percent_is_not_stored() {
        let mut zoom = Zoom::default();
        zoom.set("https://example.com", 1.25);
        assert_eq!(zoom.len(), 1);
        assert_eq!(zoom.factor("https://example.com"), Some(1.25));
        zoom.set("https://example.com", 1.0);
        assert_eq!(zoom.len(), 0);
        assert_eq!(zoom.factor("https://example.com"), None);
    }

    #[test]
    fn factors_survive_a_save_and_a_reload() {
        let root = scratch("zoom");
        let profile = Profile::open(&root).expect("profile");
        let mut zoom = Zoom::default();
        zoom.set("https://example.com", 2.0);
        zoom.set("http://127.0.0.1:8780", 0.75);
        zoom.save(&profile).expect("save");

        let loaded = Zoom::load(&profile);
        assert_eq!(loaded.value.factor("https://example.com"), Some(2.0));
        assert_eq!(loaded.value.factor("http://127.0.0.1:8780"), Some(0.75));
    }

    #[test]
    fn a_damaged_file_falls_back_to_defaults_and_is_kept() {
        let root = scratch("zoom-corrupt");
        let profile = Profile::open(&root).expect("profile");
        std::fs::write(profile.root().join("zoom.json"), b"{not json").expect("write");
        let loaded = Zoom::load(&profile);
        assert!(loaded.value.is_empty());
        assert!(loaded.notice.is_some(), "the user is told");
    }
}
