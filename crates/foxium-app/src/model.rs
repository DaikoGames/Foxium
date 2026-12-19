//! Tab state for the chrome.
//!
//! G1 needs the model for the tab strip only. A tab holds no page: the URL and
//! title are sample data until stage G3/G4 connect a real engine tab. What
//! works today is adding, closing, selecting and cycling tabs.

/// An sRGB colour with 8 bits per channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// Sample favicon colours, taken from the approved palette: sky `#66A0EB`,
/// gold `#F4A82F`, leaf `#5A8A41`.
const FAVICON_SKY: Rgb = Rgb(0x66, 0xA0, 0xEB);
const FAVICON_GOLD: Rgb = Rgb(0xF4, 0xA8, 0x2F);
const FAVICON_LEAF: Rgb = Rgb(0x5A, 0x8A, 0x41);

/// One tab entry. No page is attached in G1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    pub id: u32,
    pub title: String,
    pub url: String,
    pub color: Rgb,
    pub loading: bool,
}

/// The tab list and which entry is active.
pub struct TabModel {
    tabs: Vec<Tab>,
    active: usize,
    next_id: u32,
}

impl TabModel {
    /// A new browser window: one empty tab, no page and no URL.
    ///
    /// G1 opened with three sample tabs, because there was no engine. G3 opens
    /// with one real tab, so the address bar never shows a URL that is not
    /// loaded.
    pub fn sample() -> Self {
        Self {
            tabs: vec![Tab {
                id: 1,
                title: "New Tab".into(),
                url: String::new(),
                color: FAVICON_SKY,
                loading: false,
            }],
            active: 0,
            next_id: 2,
        }
    }

    /// The tab with `id`, if it exists.
    pub fn get_mut(&mut self, id: u32) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub fn active(&self) -> &Tab {
        &self.tabs[self.active]
    }

    /// Adds an empty tab and makes it active. Returns its id.
    pub fn add(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(Tab {
            id,
            title: "New Tab".into(),
            url: String::new(),
            color: [FAVICON_SKY, FAVICON_GOLD, FAVICON_LEAF][self.tabs.len() % 3],
            loading: false,
        });
        self.active = self.tabs.len() - 1;
        id
    }

    /// Closes the tab with `id`. The last tab is replaced by an empty one, so the
    /// window always has exactly one active tab. Returns whether `id` existed.
    pub fn close(&mut self, id: u32) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };

        if self.tabs.len() == 1 {
            self.tabs.clear();
            self.next_id += 1;
            self.active = 0;
            self.add();
            return true;
        }

        self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        } else if index == self.active {
            self.active = index.min(self.tabs.len() - 1);
        }
        true
    }

    /// Moves the tab with `id` to `index`, as `tabs.move` does. The index is
    /// clamped to the list. Returns whether `id` exists.
    pub fn move_tab(&mut self, id: u32, index: usize) -> bool {
        let Some(from) = self.tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };
        let active_id = self.tabs[self.active].id;
        let to = index.min(self.tabs.len() - 1);
        if from == to {
            return true;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        // The active tab stays the same tab, wherever it now sits.
        if let Some(position) = self.tabs.iter().position(|tab| tab.id == active_id) {
            self.active = position;
        }
        true
    }

    /// Makes `id` active. Returns whether `id` exists.
    pub fn activate(&mut self, id: u32) -> bool {
        match self.tabs.iter().position(|tab| tab.id == id) {
            Some(index) => {
                self.active = index;
                true
            }
            None => false,
        }
    }

    /// Makes the tab at `index` active, if it exists.
    pub fn activate_index(&mut self, index: usize) -> bool {
        if index < self.tabs.len() {
            self.active = index;
            true
        } else {
            false
        }
    }

    /// Activates the next tab and wraps at the end.
    pub fn next(&mut self) {
        self.active = (self.active + 1) % self.tabs.len();
    }

    /// Activates the previous tab and wraps at the start.
    pub fn previous(&mut self) {
        self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
    }
}

/// A URL without its scheme and trailing slash, for the address field.
///
/// `https://servo.org/` becomes `servo.org`, as in the approved mockup.
pub fn display_url(url: &str) -> String {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    without_scheme
        .strip_suffix('/')
        .unwrap_or(without_scheme)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A model with three tabs, as G1's sample used to open.
    fn three_tabs() -> TabModel {
        let mut model = TabModel::sample();
        model.add();
        model.add();
        model.activate(1);
        model
    }

    #[test]
    fn sample_is_one_empty_tab_and_it_is_active() {
        let model = TabModel::sample();
        assert_eq!(model.tabs().len(), 1);
        assert_eq!(model.active().id, 1);
        assert_eq!(model.active().url, "");
        assert_eq!(model.active().title, "New Tab");
    }

    #[test]
    fn add_appends_and_activates_a_tab() {
        let mut model = TabModel::sample();
        let id = model.add();
        assert_eq!(model.tabs().len(), 2);
        assert_eq!(model.active().id, id);
        assert_eq!(model.active().title, "New Tab");
    }

    #[test]
    fn a_tab_is_found_by_id() {
        let mut model = TabModel::sample();
        assert!(model.get_mut(99).is_none());
        model.get_mut(1).expect("tab 1").url = "https://example.com/".into();
        assert_eq!(model.tabs()[0].url, "https://example.com/");
    }

    #[test]
    fn ids_are_unique_after_add_and_close() {
        let mut model = TabModel::sample();
        let first = model.add();
        model.close(first);
        let second = model.add();
        assert_ne!(first, second, "a closed id is never reused");
        let ids: Vec<u32> = model.tabs().iter().map(|tab| tab.id).collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(ids.len(), unique.len());
    }

    #[test]
    fn closing_the_active_tab_selects_its_neighbour() {
        let mut model = three_tabs();
        model.activate(2);
        assert!(model.close(2));
        assert_eq!(model.active().id, 3, "the tab on the right takes over");
    }

    #[test]
    fn closing_a_tab_before_the_active_one_keeps_the_same_tab() {
        let mut model = three_tabs();
        model.activate(3);
        assert!(model.close(1));
        assert_eq!(model.active().id, 3);
    }

    #[test]
    fn closing_the_last_tab_leaves_one_empty_tab() {
        let mut model = three_tabs();
        model.activate(1);
        model.close(1);
        model.close(2);
        model.close(3);
        assert_eq!(model.tabs().len(), 1);
        assert_eq!(model.active().title, "New Tab");
    }

    #[test]
    fn closing_an_unknown_tab_changes_nothing() {
        let mut model = TabModel::sample();
        assert!(!model.close(99));
        assert_eq!(model.tabs().len(), 1);
    }

    #[test]
    fn a_tab_moves_to_an_index_and_the_active_tab_survives() {
        let mut model = three_tabs();
        let active = model.active().id;
        assert!(model.move_tab(1, 2));
        let order: Vec<u32> = model.tabs().iter().map(|tab| tab.id).collect();
        assert_eq!(order, vec![2, 3, 1]);
        assert_eq!(model.active().id, active);
        // An index past the end is the end, as in Chrome.
        assert!(model.move_tab(1, 99));
        let order: Vec<u32> = model.tabs().iter().map(|tab| tab.id).collect();
        assert_eq!(order, vec![2, 3, 1]);
        assert!(!model.move_tab(99, 0));
    }

    #[test]
    fn next_and_previous_wrap() {
        let mut model = three_tabs();
        model.activate(1);
        model.previous();
        assert_eq!(model.active().id, 3);
        model.next();
        assert_eq!(model.active().id, 1);
    }

    #[test]
    fn display_url_drops_the_scheme_and_trailing_slash() {
        assert_eq!(display_url("https://servo.org/"), "servo.org");
        assert_eq!(display_url("https://doc.rust-lang.org/std/"), "doc.rust-lang.org/std");
        assert_eq!(display_url("https://servo.org"), "servo.org");
        assert_eq!(display_url("http://localhost:8000"), "localhost:8000");
        assert_eq!(display_url(""), "");
    }
}
