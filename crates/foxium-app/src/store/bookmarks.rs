//! Bookmarks and their folders.
//!
//! Folders are one level deep, which is what the bar and the manager show. A
//! bookmark without a folder sits in the bar itself.

use std::io;

use serde::{Deserialize, Serialize};

use super::{Loaded, Profile, now};

/// A named group of bookmarks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: u64,
    pub name: String,
}

/// One saved page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: u64,
    pub title: String,
    pub url: String,
    /// `None` means the bookmarks bar itself.
    pub folder: Option<u64>,
    /// Unix seconds.
    pub added: u64,
}

/// The result of the star button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    Added(u64),
    Removed,
}

/// Every bookmark and folder in the profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bookmarks {
    next_id: u64,
    pub folders: Vec<Folder>,
    pub bookmarks: Vec<Bookmark>,
}

impl Default for Bookmarks {
    fn default() -> Self {
        Self {
            next_id: 1,
            folders: Vec::new(),
            bookmarks: Vec::new(),
        }
    }
}

impl Bookmarks {
    pub fn load(profile: &Profile) -> Loaded<Self> {
        profile.load("bookmarks.json", Self::default, |_, value| {
            serde_json::from_value(value).ok()
        })
    }

    pub fn save(&self, profile: &Profile) -> io::Result<()> {
        profile.write("bookmarks.json", self)
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Bookmarks in `folder`, in the order they were added.
    pub fn in_folder(&self, folder: Option<u64>) -> Vec<&Bookmark> {
        self.bookmarks
            .iter()
            .filter(|bookmark| bookmark.folder == folder)
            .collect()
    }

    pub fn folder(&self, id: u64) -> Option<&Folder> {
        self.folders.iter().find(|folder| folder.id == id)
    }

    pub fn bookmark(&self, id: u64) -> Option<&Bookmark> {
        self.bookmarks.iter().find(|bookmark| bookmark.id == id)
    }

    pub fn bookmark_for(&self, url: &str) -> Option<&Bookmark> {
        self.bookmarks.iter().find(|bookmark| bookmark.url == url)
    }

    /// Adds a bookmark and returns its id.
    pub fn add(&mut self, title: &str, url: &str, folder: Option<u64>) -> u64 {
        let id = self.id();
        let folder = folder.filter(|id| self.folder(*id).is_some());
        self.bookmarks.push(Bookmark {
            id,
            title: clean_title(title, url),
            url: url.to_string(),
            folder,
            added: now(),
        });
        id
    }

    /// Adds or removes the bookmark for `url`.
    pub fn toggle(&mut self, title: &str, url: &str) -> Toggle {
        if let Some(index) = self.bookmarks.iter().position(|b| b.url == url) {
            self.bookmarks.remove(index);
            Toggle::Removed
        } else {
            Toggle::Added(self.add(title, url, None))
        }
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.bookmarks.len();
        self.bookmarks.retain(|bookmark| bookmark.id != id);
        self.bookmarks.len() != before
    }

    /// Changes the title and the URL of one bookmark.
    pub fn update(&mut self, id: u64, title: &str, url: &str) -> bool {
        let Some(bookmark) = self.bookmarks.iter_mut().find(|bookmark| bookmark.id == id) else {
            return false;
        };
        bookmark.title = clean_title(title, url);
        bookmark.url = url.trim().to_string();
        true
    }

    /// Moves a bookmark to `folder`; `None` means the bar itself.
    pub fn move_to(&mut self, id: u64, folder: Option<u64>) -> bool {
        if let Some(folder) = folder {
            if self.folder(folder).is_none() {
                return false;
            }
        }
        let Some(bookmark) = self.bookmarks.iter_mut().find(|bookmark| bookmark.id == id) else {
            return false;
        };
        bookmark.folder = folder;
        true
    }

    /// Adds a folder and returns its id.
    pub fn add_folder(&mut self, name: &str) -> u64 {
        let id = self.id();
        self.folders.push(Folder {
            id,
            name: clean_folder_name(name),
        });
        id
    }

    pub fn rename_folder(&mut self, id: u64, name: &str) -> bool {
        let Some(folder) = self.folders.iter_mut().find(|folder| folder.id == id) else {
            return false;
        };
        folder.name = clean_folder_name(name);
        true
    }

    /// Removes a folder. Its bookmarks move to the bar; they are not deleted.
    pub fn remove_folder(&mut self, id: u64) -> bool {
        let before = self.folders.len();
        self.folders.retain(|folder| folder.id != id);
        if self.folders.len() == before {
            return false;
        }
        for bookmark in &mut self.bookmarks {
            if bookmark.folder == Some(id) {
                bookmark.folder = None;
            }
        }
        true
    }
}

fn clean_title(title: &str, url: &str) -> String {
    let title = title.trim();
    if title.is_empty() {
        url.to_string()
    } else {
        title.to_string()
    }
}

fn clean_folder_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        "New folder".to_string()
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::scratch;
    use super::*;

    #[test]
    fn a_bookmark_is_added_and_found_by_url() {
        let mut bookmarks = Bookmarks::default();
        let id = bookmarks.add("Servo", "https://servo.org/", None);
        assert_eq!(bookmarks.in_folder(None).len(), 1);
        assert_eq!(bookmarks.bookmark_for("https://servo.org/").expect("found").id, id);
        assert!(bookmarks.bookmark_for("https://other.example/").is_none());
    }

    #[test]
    fn the_star_toggles_once() {
        let mut bookmarks = Bookmarks::default();
        assert_eq!(bookmarks.toggle("Servo", "https://servo.org/"), Toggle::Added(1));
        assert_eq!(bookmarks.bookmarks.len(), 1);
        assert_eq!(bookmarks.toggle("Servo", "https://servo.org/"), Toggle::Removed);
        assert!(bookmarks.bookmarks.is_empty());
    }

    #[test]
    fn an_empty_title_falls_back_to_the_url() {
        let mut bookmarks = Bookmarks::default();
        bookmarks.add("   ", "https://example.org/", None);
        assert_eq!(bookmarks.bookmarks[0].title, "https://example.org/");
    }

    #[test]
    fn bookmarks_move_between_a_folder_and_the_bar() {
        let mut bookmarks = Bookmarks::default();
        let folder = bookmarks.add_folder("Reading");
        let first = bookmarks.add("One", "https://one.example/", None);
        let second = bookmarks.add("Two", "https://two.example/", Some(folder));

        assert_eq!(bookmarks.in_folder(None).len(), 1);
        assert_eq!(bookmarks.in_folder(Some(folder)).len(), 1);

        assert!(bookmarks.move_to(first, Some(folder)));
        assert_eq!(bookmarks.in_folder(Some(folder)).len(), 2);
        assert!(bookmarks.move_to(first, None));
        assert_eq!(bookmarks.in_folder(Some(folder)).len(), 1);
        assert_eq!(bookmarks.bookmark(second).expect("second").folder, Some(folder));

        assert!(!bookmarks.move_to(first, Some(999)), "an unknown folder is refused");
        assert!(!bookmarks.move_to(999, None), "an unknown bookmark is refused");
    }

    #[test]
    fn a_folder_can_be_renamed_and_removed_without_losing_bookmarks() {
        let mut bookmarks = Bookmarks::default();
        let folder = bookmarks.add_folder("  ");
        assert_eq!(bookmarks.folder(folder).expect("folder").name, "New folder");
        assert!(bookmarks.rename_folder(folder, "Reading"));
        assert_eq!(bookmarks.folder(folder).expect("folder").name, "Reading");

        bookmarks.add("Inside", "https://inside.example/", Some(folder));
        assert!(bookmarks.remove_folder(folder));
        assert_eq!(bookmarks.in_folder(None).len(), 1, "the bookmark moved to the bar");
        assert_eq!(bookmarks.bookmarks.len(), 1, "nothing was deleted");
        assert!(!bookmarks.remove_folder(folder));
    }

    #[test]
    fn edit_and_remove_change_one_bookmark() {
        let mut bookmarks = Bookmarks::default();
        let id = bookmarks.add("Old", "https://old.example/", None);
        assert!(bookmarks.update(id, "New", "https://new.example/"));
        assert_eq!(bookmarks.bookmark(id).expect("bookmark").url, "https://new.example/");
        assert_eq!(bookmarks.bookmark(id).expect("bookmark").title, "New");
        assert!(bookmarks.remove(id));
        assert!(!bookmarks.remove(id));
    }

    #[test]
    fn bookmarks_persist_across_a_reopen() {
        let root = scratch("bookmarks");
        let profile = Profile::open(&root).expect("profile");

        let mut bookmarks = Bookmarks::default();
        let folder = bookmarks.add_folder("Work");
        bookmarks.add("Servo", "https://servo.org/", Some(folder));
        bookmarks.add("Rust", "https://www.rust-lang.org/", None);
        bookmarks.save(&profile).expect("save");

        let loaded = Bookmarks::load(&profile);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.value, bookmarks);
        assert_eq!(loaded.value.in_folder(Some(folder)).len(), 1);
        assert_eq!(loaded.value.in_folder(None).len(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ids_are_unique_after_removals() {
        let mut bookmarks = Bookmarks::default();
        let first = bookmarks.add("One", "https://one.example/", None);
        bookmarks.remove(first);
        let second = bookmarks.add("Two", "https://two.example/", None);
        assert_ne!(first, second);
    }
}
