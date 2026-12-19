//! G8.3: the browser-owned permission service.
//!
//! This is the one place that decides what a web page may use. It owns three
//! things and no others:
//!
//! 1. **A record per origin and feature.** An origin is the exact origin string
//!    the engine reports (`scheme://host:port`), so a grant for
//!    `http://127.0.0.1:8812` never answers for `http://127.0.0.1:9000` and an
//!    opaque origin (`null`) matches nothing else.
//! 2. **A scope.** A session grant lives in memory and dies with the process; a
//!    persistent grant is written to `permissions.json` in the profile.
//! 3. **A policy per API.** Some features have no implementation in Foxium
//!    (there is no camera, microphone, geolocation provider or notification
//!    backend), so they are refused without a prompt. A prompt there would ask
//!    for a permission the browser cannot honour, and the page would still
//!    fail afterwards: a lie with extra steps.
//!
//! Extension permissions are **not** here. They live in
//! `crates/foxium-app/src/extensions/permissions.rs` and are granted at install
//! time by the manifest. A website can never reach an extension permission, and
//! an extension can never reach a website grant. Only the shape of a record is
//! shared.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

#[cfg(test)]
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::store::Profile;

/// The file in the profile that keeps the persistent grants.
pub const FILE: &str = "permissions.json";

/// What the browser does with one feature when a page asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Ask the user, unless a grant or a refusal is already stored.
    Ask,
    /// Refuse without a prompt, because the browser has no implementation to
    /// hand out. The page learns a definite "denied".
    Refuse,
}

/// The lifetime of a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Until the browser quits.
    Session,
    /// Until the user revokes it, across restarts.
    Persistent,
}

/// What the browser remembers about one origin and feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Granted(Scope),
    Denied,
}

impl Decision {
    pub fn is_granted(self) -> bool {
        matches!(self, Decision::Granted(_))
    }
}

/// One stored record, as the file holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    origin: String,
    feature: String,
    allow: bool,
    scope: Scope,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    /// The records that outlive the process. Session records are never here.
    records: Vec<Record>,
}

/// The permission service of one browser window.
pub struct Permissions {
    profile: Option<Rc<Profile>>,
    /// origin -> feature -> record. A `BTreeMap` keeps the file stable.
    records: RefCell<BTreeMap<String, BTreeMap<String, (bool, Scope)>>>,
}

impl Permissions {
    /// Opens the store of `profile`, or an empty in-memory store for a test.
    pub fn open(profile: Option<Rc<Profile>>) -> Self {
        let mut records: BTreeMap<String, BTreeMap<String, (bool, Scope)>> = BTreeMap::new();
        if let Some(profile) = &profile {
            let file: File = profile.load(FILE, File::default, |_, _| None).value;
            for record in file.records {
                // A file hand-edited to hold a session scope is read as a
                // persistent one: the user asked for it to survive, so it does
                // not silently disappear.
                let scope = match record.scope {
                    Scope::Persistent => Scope::Persistent,
                    Scope::Session => Scope::Persistent,
                };
                records
                    .entry(record.origin)
                    .or_default()
                    .insert(record.feature, (record.allow, scope));
            }
        }
        Self {
            profile,
            records: RefCell::new(records),
        }
    }

    /// The service of a fresh temporary profile, for tests.
    #[cfg(test)]
    fn scratch(directory: &PathBuf) -> Self {
        let profile = Profile::open(directory).expect("a scratch profile opens");
        Self::open(Some(Rc::new(profile)))
    }

    /// The policy for one feature name, as the engine reports it.
    pub fn policy(feature: &str) -> Policy {
        match feature {
            // The browser really implements this one: the storage backend
            // honours `navigator.storage.persist()`.
            "persistent-storage" => Policy::Ask,
            // G8.4: the browser really reads the system clipboard for a page
            // that has the user's answer, so this feature is askable. A read
            // that belongs to a paste the browser started does not come here:
            // the user already pressed the key (see `window.rs`).
            "clipboard-read" => Policy::Ask,
            // G8.5: the browser really shows a desktop notification for a page
            // the user allowed, so this feature is askable.
            "notifications" => Policy::Ask,
            // G8.5: the browser really asks the system location service
            // (GeoClue) for a position, so this feature is askable. A grant is
            // permission to ask in the future, never a stored position.
            "geolocation" => Policy::Ask,
            // Everything else has no implementation in this build. Refusing is
            // the honest answer: a grant would leave the page failing later.
            _ => Policy::Refuse,
        }
    }

    /// The sentence a prompt shows for a feature the browser implements.
    pub fn explanation(feature: &str) -> &'static str {
        match feature {
            "persistent-storage" => {
                "Keep this site's data on this computer, and do not clear it when storage is low."
            }
            "clipboard-read" => {
                "Read the text you copied and give it to this site when its script asks."
            }
            "notifications" => {
                "Show notifications on your desktop. Each one names this site."
            }
            "geolocation" => {
                "Ask the system location service where this computer is, and give the position to this site. Nothing is stored and nothing is sent to Foxium."
            }
            _ => "This browser has no implementation of this feature.",
        }
    }

    /// What is stored for exactly this origin and feature, if anything.
    pub fn lookup(&self, origin: &str, feature: &str) -> Option<Decision> {
        let records = self.records.borrow();
        let (allow, scope) = *records.get(origin)?.get(feature)?;
        Some(if allow {
            Decision::Granted(scope)
        } else {
            Decision::Denied
        })
    }

    /// The answer for a request, before the user is asked.
    ///
    /// `None` means the browser must ask: nothing is stored and the feature is
    /// implemented. A refused feature never returns `None`.
    pub fn pending_decision(&self, origin: &str, feature: &str) -> Option<Decision> {
        if Self::policy(feature) == Policy::Refuse {
            return Some(Decision::Denied);
        }
        self.lookup(origin, feature)
    }

    /// Stores the user's answer and writes the persistent part to the profile.
    pub fn remember(&self, origin: &str, feature: &str, allow: bool, scope: Scope) {
        if Self::policy(feature) == Policy::Refuse {
            // A refused feature is never stored as granted, even if a caller
            // asks for it: that would outlive the code that refused it.
            return;
        }
        {
            let mut records = self.records.borrow_mut();
            let entry = records.entry(origin.to_string()).or_default();
            // A session answer must not downgrade a persistent grant the user
            // already gave for the same origin and feature.
            if let Some((stored_allow, stored_scope)) = entry.get(feature)
                && *stored_allow
                && *stored_scope == Scope::Persistent
                && allow
                && scope == Scope::Session
            {
                return;
            }
            entry.insert(feature.to_string(), (allow, scope));
        }
        self.save();
    }

    /// Removes one record. The next request asks again.
    pub fn revoke(&self, origin: &str, feature: &str) -> bool {
        let removed = {
            let mut records = self.records.borrow_mut();
            let removed = records
                .get_mut(origin)
                .map(|features| features.remove(feature).is_some())
                .unwrap_or(false);
            if records.get(origin).is_some_and(BTreeMap::is_empty) {
                records.remove(origin);
            }
            removed
        };
        if removed {
            self.save();
        }
        removed
    }

    /// Removes every record of one origin.
    pub fn revoke_origin(&self, origin: &str) -> usize {
        let count = self
            .records
            .borrow_mut()
            .remove(origin)
            .map(|features| features.len())
            .unwrap_or(0);
        if count > 0 {
            self.save();
        }
        count
    }

    /// Removes every record of every origin.
    pub fn revoke_all(&self) -> usize {
        let count = self.records.borrow_mut().values().map(BTreeMap::len).sum();
        self.records.borrow_mut().clear();
        if count > 0 {
            self.save();
        }
        count
    }

    /// Drops the session grants. Persistent grants stay.
    pub fn clear_session(&self) -> usize {
        let mut count = 0;
        {
            let mut records = self.records.borrow_mut();
            for features in records.values_mut() {
                let before = features.len();
                features.retain(|_, (_, scope)| *scope == Scope::Persistent);
                count += before - features.len();
            }
            records.retain(|_, features| !features.is_empty());
        }
        if count > 0 {
            // Session records are not in the file; a rewrite keeps it exactly
            // in step with memory.
            self.save();
        }
        count
    }

    /// Every record, sorted by origin and feature, for tests and a future
    /// settings view.
    pub fn all(&self) -> Vec<(String, String, Decision)> {
        let mut rows = Vec::new();
        for (origin, features) in self.records.borrow().iter() {
            for (feature, (allow, scope)) in features {
                rows.push((
                    origin.clone(),
                    feature.clone(),
                    if *allow {
                        Decision::Granted(*scope)
                    } else {
                        Decision::Denied
                    },
                ));
            }
        }
        rows
    }

    /// The origins that have at least one record.
    pub fn origins(&self) -> HashSet<String> {
        self.records.borrow().keys().cloned().collect()
    }

    /// Writes the persistent records to the profile. Failure is logged, never
    /// silent: a grant the user gave but the disk dropped would otherwise be
    /// forgotten without a word.
    fn save(&self) {
        let Some(profile) = &self.profile else {
            return;
        };
        let records: Vec<Record> = self
            .records
            .borrow()
            .iter()
            .flat_map(|(origin, features)| {
                features
                    .iter()
                    .filter(|(_, (_, scope))| *scope == Scope::Persistent)
                    .map(|(feature, (allow, scope))| Record {
                        origin: origin.clone(),
                        feature: feature.clone(),
                        allow: *allow,
                        scope: *scope,
                    })
            })
            .collect();
        if let Err(error) = profile.write(FILE, &File { records }) {
            tracing::warn!(%error, "cannot save the permission records");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "foxium-permissions-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn reopen(path: &Path) -> Permissions {
        let profile = Profile::open(path).expect("the profile opens");
        Permissions::open(Some(Rc::new(profile)))
    }

    #[test]
    fn a_grant_is_remembered_for_its_own_origin_only() {
        let path = directory("origin");
        let permissions = Permissions::scratch(&path);
        permissions.remember(
            "http://127.0.0.1:8812",
            "persistent-storage",
            true,
            Scope::Persistent,
        );
        assert_eq!(
            permissions.lookup("http://127.0.0.1:8812", "persistent-storage"),
            Some(Decision::Granted(Scope::Persistent))
        );
        // Another port is another origin, and a portless host is another one
        // again: neither may see the grant.
        assert_eq!(
            permissions.lookup("http://127.0.0.1:9000", "persistent-storage"),
            None
        );
        assert_eq!(
            permissions.lookup("http://127.0.0.1", "persistent-storage"),
            None
        );
        assert_eq!(
            permissions.lookup("https://127.0.0.1:8812", "persistent-storage"),
            None
        );
        // An opaque origin can never match a tuple origin.
        assert_eq!(permissions.lookup("null", "persistent-storage"), None);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn a_denial_is_remembered_and_asks_no_second_time() {
        let path = directory("deny");
        let permissions = Permissions::scratch(&path);
        assert_eq!(
            permissions.pending_decision("http://a.example", "persistent-storage"),
            None,
            "a fresh origin must ask"
        );
        permissions.remember("http://a.example", "persistent-storage", false, Scope::Session);
        assert_eq!(
            permissions.pending_decision("http://a.example", "persistent-storage"),
            Some(Decision::Denied)
        );
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn a_persistent_grant_survives_a_restart_and_a_session_grant_does_not() {
        let path = directory("scope");
        {
            let permissions = Permissions::scratch(&path);
            permissions.remember("http://a.example", "persistent-storage", true, Scope::Persistent);
            permissions.remember("http://b.example", "persistent-storage", true, Scope::Session);
            assert_eq!(permissions.all().len(), 2);
        }
        let reopened = reopen(&path);
        assert_eq!(
            reopened.lookup("http://a.example", "persistent-storage"),
            Some(Decision::Granted(Scope::Persistent)),
            "a persistent grant must survive"
        );
        assert_eq!(
            reopened.lookup("http://b.example", "persistent-storage"),
            None,
            "a session grant must not survive"
        );
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn clearing_the_session_keeps_the_persistent_grants() {
        let path = directory("clear");
        let permissions = Permissions::scratch(&path);
        permissions.remember("http://a.example", "persistent-storage", true, Scope::Persistent);
        permissions.remember("http://b.example", "persistent-storage", true, Scope::Session);
        assert_eq!(permissions.clear_session(), 1);
        assert_eq!(
            permissions.lookup("http://b.example", "persistent-storage"),
            None
        );
        assert_eq!(
            permissions.lookup("http://a.example", "persistent-storage"),
            Some(Decision::Granted(Scope::Persistent))
        );
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn a_revoked_grant_asks_again_and_is_gone_from_disk() {
        let path = directory("revoke");
        {
            let permissions = Permissions::scratch(&path);
            permissions.remember("http://a.example", "persistent-storage", true, Scope::Persistent);
            assert!(permissions.revoke("http://a.example", "persistent-storage"));
            assert!(!permissions.revoke("http://a.example", "persistent-storage"));
            assert_eq!(
                permissions.pending_decision("http://a.example", "persistent-storage"),
                None
            );
        }
        assert_eq!(reopen(&path).all().len(), 0, "revocation must reach the file");
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn a_session_answer_cannot_downgrade_a_persistent_grant() {
        let path = directory("downgrade");
        let permissions = Permissions::scratch(&path);
        permissions.remember("http://a.example", "persistent-storage", true, Scope::Persistent);
        permissions.remember("http://a.example", "persistent-storage", true, Scope::Session);
        assert_eq!(
            permissions.lookup("http://a.example", "persistent-storage"),
            Some(Decision::Granted(Scope::Persistent))
        );
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn a_feature_the_browser_cannot_honour_is_refused_without_a_prompt() {
        let path = directory("policy");
        let permissions = Permissions::scratch(&path);
        for feature in [
            "camera",
            "microphone",
            "midi",
            "push",
            "bluetooth",
            "screen-wake-lock",
            "gamepad",
            "device-info",
            "background-sync",
            "speaker",
            "unknown",
        ] {
            assert_eq!(
                Permissions::policy(feature),
                Policy::Refuse,
                "{feature} has no implementation and must be refused"
            );
            assert_eq!(
                permissions.pending_decision("http://a.example", feature),
                Some(Decision::Denied),
                "{feature} must never prompt"
            );
            // Even a caller that tries to grant it cannot store a grant.
            permissions.remember("http://a.example", feature, true, Scope::Persistent);
            assert_eq!(permissions.lookup("http://a.example", feature), None);
        }
        assert_eq!(
            Permissions::policy("persistent-storage"),
            Policy::Ask,
            "persistent storage is implemented and may be granted"
        );
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn clipboard_read_is_askable_and_a_session_answer_stays_in_memory() {
        assert_eq!(Permissions::policy("clipboard-read"), Policy::Ask);
        let path = directory("clipboard-read");
        let permissions = Permissions::scratch(&path);
        assert_eq!(
            permissions.pending_decision("http://a.example", "clipboard-read"),
            None,
            "nothing is stored, so the browser must ask"
        );
        permissions.remember("http://a.example", "clipboard-read", true, Scope::Session);
        assert_eq!(
            permissions.pending_decision("http://a.example", "clipboard-read"),
            Some(Decision::Granted(Scope::Session))
        );
        // Another origin sees nothing.
        assert_eq!(
            permissions.pending_decision("http://b.example", "clipboard-read"),
            None
        );
        permissions.clear_session();
        assert_eq!(
            permissions.pending_decision("http://a.example", "clipboard-read"),
            None
        );
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn notifications_and_geolocation_are_askable_and_separate() {
        // G8.5: both features have a real implementation behind them, so both
        // prompt. They are separate records: a grant for one never answers for
        // the other, and a grant for one origin never answers for another.
        assert_eq!(Permissions::policy("notifications"), Policy::Ask);
        assert_eq!(Permissions::policy("geolocation"), Policy::Ask);
        let path = directory("g8-5-policy");
        let permissions = Permissions::scratch(&path);
        assert_eq!(
            permissions.pending_decision("http://a.example", "geolocation"),
            None,
            "nothing is stored, so the browser must ask"
        );
        permissions.remember("http://a.example", "geolocation", true, Scope::Session);
        assert_eq!(
            permissions.pending_decision("http://a.example", "geolocation"),
            Some(Decision::Granted(Scope::Session))
        );
        // The other feature of the same origin is still unasked.
        assert_eq!(
            permissions.pending_decision("http://a.example", "notifications"),
            None
        );
        // Another origin is still unasked, for both features.
        assert_eq!(
            permissions.pending_decision("http://b.example", "geolocation"),
            None
        );
        // A denial is a decision, not a prompt.
        permissions.remember("http://b.example", "notifications", false, Scope::Session);
        assert_eq!(
            permissions.pending_decision("http://b.example", "notifications"),
            Some(Decision::Denied)
        );
        // Revocation takes effect at once.
        assert!(permissions.revoke("http://a.example", "geolocation"));
        assert_eq!(
            permissions.pending_decision("http://a.example", "geolocation"),
            None
        );
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn revoking_one_origin_leaves_the_others() {
        let path = directory("origins");
        let permissions = Permissions::scratch(&path);
        permissions.remember("http://a.example", "persistent-storage", true, Scope::Persistent);
        permissions.remember("http://b.example", "persistent-storage", true, Scope::Persistent);
        assert_eq!(permissions.revoke_origin("http://a.example"), 1);
        assert_eq!(permissions.origins().len(), 1);
        assert_eq!(
            permissions.lookup("http://b.example", "persistent-storage"),
            Some(Decision::Granted(Scope::Persistent))
        );
        assert_eq!(permissions.revoke_all(), 1);
        assert!(permissions.origins().is_empty());
        let _ = std::fs::remove_dir_all(&path);
    }
}
