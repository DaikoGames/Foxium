//! The shortcut tiles on the Foxium new-tab page.
//!
//! Each tile is a name and a URL. The page shows them in order; the user adds
//! and removes them from the page itself and from the settings window.

use std::io;

use serde::{Deserialize, Serialize};

use super::{Loaded, Profile};

/// One tile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortcut {
    pub id: u64,
    pub title: String,
    pub url: String,
}

/// Every tile, in display order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shortcuts {
    next_id: u64,
    pub items: Vec<Shortcut>,
}

impl Default for Shortcuts {
    fn default() -> Self {
        Self {
            next_id: 1,
            items: Vec::new(),
        }
    }
}

impl Shortcuts {
    /// Three tiles a new profile starts with. They are removed like any other.
    pub fn starter() -> Self {
        let mut shortcuts = Self::default();
        shortcuts.add("Servo", "https://servo.org/");
        shortcuts.add("Rust", "https://www.rust-lang.org/");
        shortcuts.add("Wikipedia", "https://en.wikipedia.org/");
        shortcuts
    }

    pub fn load(profile: &Profile) -> Loaded<Self> {
        profile.load("newtab.json", Self::starter, |_, value| {
            serde_json::from_value(value).ok()
        })
    }

    pub fn save(&self, profile: &Profile) -> io::Result<()> {
        profile.write("newtab.json", self)
    }

    pub fn add(&mut self, title: &str, url: &str) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Shortcut {
            id,
            title: title.trim().to_string(),
            url: url.trim().to_string(),
        });
        id
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        self.items.len() != before
    }

    /// The letter shown on a tile that has no title.
    pub fn initial(title: &str) -> String {
        title
            .chars()
            .find(|character| !character.is_whitespace())
            .map(|character| character.to_uppercase().to_string())
            .unwrap_or_else(|| "?".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::scratch;
    use super::*;

    #[test]
    fn a_new_profile_has_three_tiles() {
        let shortcuts = Shortcuts::starter();
        assert_eq!(shortcuts.items.len(), 3);
        assert_eq!(shortcuts.items[0].title, "Servo");
        assert!(shortcuts.items.iter().all(|item| item.url.starts_with("https://")));
    }

    #[test]
    fn tiles_can_be_added_edited_and_removed() {
        let mut shortcuts = Shortcuts::default();
        let id = shortcuts.add("  Docs ", " https://docs.rs/ ");
        assert_eq!(shortcuts.items[0].title, "Docs");
        assert_eq!(shortcuts.items[0].url, "https://docs.rs/");

        assert!(shortcuts.remove(id));
        assert!(!shortcuts.remove(id));
        assert!(shortcuts.items.is_empty());
    }

    #[test]
    fn a_tile_without_a_title_gets_a_letter() {
        assert_eq!(Shortcuts::initial("Servo"), "S");
        assert_eq!(Shortcuts::initial("  rust"), "R");
        assert_eq!(Shortcuts::initial(""), "?");
        assert_eq!(Shortcuts::initial("ä"), "Ä");
    }

    #[test]
    fn tiles_persist_across_a_reopen() {
        let root = scratch("newtab");
        let profile = Profile::open(&root).expect("profile");

        let mut shortcuts = Shortcuts::starter();
        shortcuts.remove(shortcuts.items[0].id);
        shortcuts.add("Docs", "https://docs.rs/");
        shortcuts.save(&profile).expect("save");

        let loaded = Shortcuts::load(&profile);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.value, shortcuts);
        assert_eq!(loaded.value.items.len(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_file_gives_the_starter_tiles() {
        let root = scratch("newtab-missing");
        let profile = Profile::open(&root).expect("profile");
        let loaded = Shortcuts::load(&profile);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.value.items.len(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }
}
