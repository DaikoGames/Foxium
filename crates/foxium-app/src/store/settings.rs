//! Browser settings: everything the settings window can change.
//!
//! One JSON document, written on every change. Fields are `serde`-defaulted, so
//! a file written by an older Foxium still loads and a field added later gets
//! its default instead of a parse error.

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{Loaded, Profile};

/// What the first tab shows at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Startup {
    NewTab,
    Homepage,
}

impl Startup {
    pub const ALL: [Self; 2] = [Self::NewTab, Self::Homepage];

    pub fn label(self) -> &'static str {
        match self {
            Self::NewTab => "Open the new tab page",
            Self::Homepage => "Open my homepage",
        }
    }
}

/// Which theme the user picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeChoice {
    Dark,
    Light,
    System,
}

impl ThemeChoice {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::System];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::System => "Follow system",
        }
    }
}

/// Row spacing of the chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Density {
    Comfortable,
    Compact,
}

impl Density {
    pub const ALL: [Self; 2] = [Self::Comfortable, Self::Compact];

    pub fn label(self) -> &'static str {
        match self {
            Self::Comfortable => "Comfortable",
            Self::Compact => "Compact",
        }
    }
}

/// The search engine behind the omnibox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchEngine {
    DuckDuckGo,
    Google,
    Bing,
    Startpage,
    Custom,
}

impl SearchEngine {
    pub const ALL: [Self; 5] = [
        Self::DuckDuckGo,
        Self::Google,
        Self::Bing,
        Self::Startpage,
        Self::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Google => "Google",
            Self::Bing => "Bing",
            Self::Startpage => "Startpage",
            Self::Custom => "Custom template",
        }
    }

    /// The template for this engine, `{query}` included.
    pub fn template(self) -> &'static str {
        match self {
            Self::DuckDuckGo => "https://duckduckgo.com/?q={query}",
            Self::Google => "https://www.google.com/search?q={query}",
            Self::Bing => "https://www.bing.com/search?q={query}",
            Self::Startpage => "https://www.startpage.com/sp/search?query={query}",
            Self::Custom => "",
        }
    }
}

/// Every setting G4 exposes. Each one is used by something that works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Shown by the Home button and, if chosen, at startup.
    pub homepage: String,
    pub startup: Startup,
    /// Absolute path. Empty means the platform download directory.
    pub download_dir: String,
    pub search_engine: SearchEngine,
    /// Used by `SearchEngine::Custom`; must contain `{query}`.
    pub search_template: String,
    pub theme: ThemeChoice,
    pub density: Density,
    /// 0 keeps history for ever.
    pub history_days: u32,
    /// 0 keeps every entry the age limit allows.
    pub history_max: u32,
    pub show_bookmarks_bar: bool,
    pub show_status_bar: bool,
    /// G5.2: when false, an installed extension is not written to the profile
    /// and the saved list is not loaded at the next start.
    pub keep_extensions: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            homepage: String::new(),
            startup: Startup::NewTab,
            download_dir: default_download_dir(),
            search_engine: SearchEngine::DuckDuckGo,
            search_template: String::new(),
            theme: ThemeChoice::Dark,
            density: Density::Comfortable,
            history_days: 90,
            history_max: 10_000,
            show_bookmarks_bar: true,
            show_status_bar: true,
            keep_extensions: true,
        }
    }
}

/// The platform download directory, or `Downloads` under the home directory.
pub fn default_download_dir() -> String {
    dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
        .unwrap_or_else(|| PathBuf::from("."))
        .to_string_lossy()
        .into_owned()
}

impl Settings {
    /// Loads `settings.json`. A damaged or newer file gives defaults and a
    /// notice; the damaged file itself is kept by [`Profile`].
    pub fn load(profile: &Profile) -> Loaded<Self> {
        profile.load("settings.json", Self::default, |_, value| {
            // A pre-G4 settings file was a flat object; `#[serde(default)]`
            // fills the fields it does not have.
            serde_json::from_value(value).ok()
        })
    }

    pub fn save(&self, profile: &Profile) -> io::Result<()> {
        profile.write("settings.json", self)
    }

    /// The template actually used: the engine's own, or the custom one.
    pub fn search_template(&self) -> &str {
        let custom = self.search_template.trim();
        if self.search_engine == SearchEngine::Custom {
            // A custom template without the placeholder would silently search
            // nothing, so the default engine takes over.
            if custom.contains("{query}") {
                return custom;
            }
            return SearchEngine::DuckDuckGo.template();
        }
        self.search_engine.template()
    }

    /// A search URL for `query`, percent-encoded.
    pub fn search_url(&self, query: &str) -> String {
        self.search_template()
            .replace("{query}", &encode_query(query))
    }

    /// The directory downloads go to, falling back to the platform default.
    pub fn download_directory(&self) -> PathBuf {
        let configured = self.download_dir.trim();
        if configured.is_empty() {
            return PathBuf::from(default_download_dir());
        }
        PathBuf::from(configured)
    }

    /// The URL the Home button and the homepage startup go to, if set.
    pub fn homepage_url(&self) -> Option<&str> {
        let homepage = self.homepage.trim();
        if homepage.is_empty() {
            None
        } else {
            Some(homepage)
        }
    }
}

/// Percent-encodes a search query, keeping only characters that are safe in a
/// query string.
pub fn encode_query(query: &str) -> String {
    let mut encoded = String::with_capacity(query.len());
    for byte in query.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char)
            }
            b' ' => encoded.push('+'),
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::super::testing::scratch;
    use super::*;

    #[test]
    fn defaults_are_usable_and_offline() {
        let settings = Settings::default();
        assert_eq!(settings.startup, Startup::NewTab);
        assert_eq!(settings.theme, ThemeChoice::Dark);
        assert_eq!(settings.history_days, 90);
        assert!(!settings.download_directory().as_os_str().is_empty());
        assert_eq!(settings.search_url("servo browser"), "https://duckduckgo.com/?q=servo+browser");
    }

    #[test]
    fn a_query_is_encoded() {
        assert_eq!(encode_query("a b"), "a+b");
        assert_eq!(encode_query("c++ & rust"), "c%2B%2B+%26+rust");
        assert_eq!(encode_query("100%"), "100%25");
        assert_eq!(encode_query("ä"), "%C3%A4");
    }

    #[test]
    fn every_engine_builds_a_search_url() {
        for engine in SearchEngine::ALL {
            let mut settings = Settings::default();
            settings.search_engine = engine;
            if engine == SearchEngine::Custom {
                settings.search_template = "https://search.example/?q={query}".into();
            }
            let url = settings.search_url("fox");
            assert!(url.contains("fox"), "{engine:?} keeps the query: {url}");
            assert!(url.starts_with("https://"), "{engine:?} is https: {url}");
        }
    }

    #[test]
    fn a_custom_template_without_the_placeholder_falls_back() {
        let settings = Settings {
            search_engine: SearchEngine::Custom,
            search_template: "https://broken.example/search".into(),
            ..Settings::default()
        };
        assert_eq!(settings.search_template(), SearchEngine::DuckDuckGo.template());
    }

    #[test]
    fn settings_round_trip_and_survive_a_missing_field() {
        let root = scratch("settings");
        let profile = Profile::open(&root).expect("profile");

        let settings = Settings {
            homepage: "https://servo.org/".into(),
            theme: ThemeChoice::Light,
            density: Density::Compact,
            history_days: 7,
            search_engine: SearchEngine::Custom,
            search_template: "https://s.example/?q={query}".into(),
            ..Settings::default()
        };
        settings.save(&profile).expect("save");

        let loaded = Settings::load(&profile);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.value, settings);

        // A field added after this file was written gets its default.
        let text = std::fs::read_to_string(profile.path("settings.json")).expect("read");
        let mut value: serde_json::Value = serde_json::from_str(&text).expect("json");
        value["data"].as_object_mut().expect("data").remove("density");
        std::fs::write(profile.path("settings.json"), value.to_string()).expect("write");

        let loaded = Settings::load(&profile);
        assert_eq!(loaded.value.density, Density::Comfortable);
        assert_eq!(loaded.value.homepage, "https://servo.org/");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_damaged_settings_file_still_opens_the_browser() {
        let root = scratch("settings-bad");
        let profile = Profile::open(&root).expect("profile");
        std::fs::write(profile.path("settings.json"), b"not json at all").expect("write");

        let loaded = Settings::load(&profile);
        assert!(matches!(
            loaded.notice,
            Some(super::super::Notice::Corrupt { .. })
        ));
        assert_eq!(loaded.value, Settings::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_homepage_means_no_homepage() {
        let mut settings = Settings::default();
        assert_eq!(settings.homepage_url(), None);
        settings.homepage = "  ".into();
        assert_eq!(settings.homepage_url(), None);
        settings.homepage = "https://example.org/".into();
        assert_eq!(settings.homepage_url(), Some("https://example.org/"));
    }
}
