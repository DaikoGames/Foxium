//! The persistent list of installed extensions.
//!
//! The registry is one document in the profile, `extensions.json`, with the
//! same envelope and the same atomic writes as every other Foxium store. Each
//! entry records where the extension came from, where its files live, whether
//! it is enabled, what it asked for and whether this build can honour it. The
//! entry, not the directory, is the truth: a directory without an entry is not
//! installed, and an extension that fails to load keeps its entry so the
//! Extension Manager can show why.
//!
//! Two rules protect the user's installation:
//!
//! - an extension is never silently replaced — a second install of the same
//!   name is refused, and the user has to remove the first one;
//! - an id is never reused — a removed extension's id stays gone, so stored
//!   data cannot be picked up by a different extension later.

use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::store::{Loaded, Profile};

use super::permissions;

/// The registry document in the profile.
pub const FILE: &str = "extensions.json";
/// The most extensions one profile holds.
pub const MAX_EXTENSIONS: usize = 128;
/// The directory that holds the installed copies.
const EXTENSIONS_DIR: &str = "extensions";
/// The directory that holds the per-extension storage files.
const STORAGE_DIR: &str = "extension-storage";

/// Where an installed extension came from. G5 had folders and ZIPs; G5.1 adds
/// the two official package formats. `store` says which store delivered it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallSource {
    /// A local directory the user picked.
    #[default]
    Directory,
    /// A ZIP archive the user picked.
    Zip,
    /// A Chrome CRX3 package: a signed ZIP from the Chrome Web Store or a file.
    Crx,
    /// A Firefox XPI package: a signed ZIP from Firefox Add-ons or a file.
    Xpi,
}

impl InstallSource {
    /// One word for the Extension Manager.
    pub fn label(self) -> &'static str {
        match self {
            Self::Directory => "local folder",
            Self::Zip => "ZIP archive",
            Self::Crx => "CRX package",
            Self::Xpi => "XPI package",
        }
    }
}

/// An update the browser has verified and not installed yet.
///
/// Nothing is downloaded twice and nothing is installed from this record alone:
/// [`crate::extensions::install`] runs the whole package check again when the
/// user asks for the update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    /// The version the store offers, as the package's own manifest says it.
    pub version: String,
    /// The official URL the package came from.
    pub download_url: String,
    /// Permissions the new package asks for that the installed one does not
    /// have. A non-empty list needs the user's consent before installing.
    #[serde(default)]
    pub permissions_added: Vec<String>,
    /// When the check ran, in seconds since the epoch.
    pub checked_at: u64,
}

/// One installed extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledExtension {
    /// 32 lowercase hex characters, made once at installation.
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub source: InstallSource,
    /// Absolute path of the installed copy inside the profile.
    pub directory: String,
    pub enabled: bool,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default)]
    pub host_permissions: Vec<String>,
    /// G6.5: optional API permissions the user has approved. A required
    /// permission lives in `permissions`; this list holds only the ones the
    /// user granted later, through `permissions.request` or the Extension
    /// Manager. `remove` takes an entry out again.
    #[serde(default)]
    pub granted_permissions: Vec<String>,
    /// G6.5: optional host patterns the user has approved.
    #[serde(default)]
    pub granted_host_permissions: Vec<String>,
    pub manifest_version: u32,
    /// Whether this build can load it at all.
    pub compatible: bool,
    /// Everything about it this build cannot honour.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// When it was installed, in seconds since the epoch.
    pub installed_at: u64,
    /// True for an unsigned extension the user installed from disk.
    pub developer_mode: bool,
    /// The store that delivered it, if one did. `source` then says which
    /// package format it arrived in.
    #[serde(default)]
    pub store: Option<crate::extensions::store::Store>,
    /// The identity the package's own ecosystem gave it: the 32-letter Chrome
    /// id for a CRX, the Gecko id (`name@example.org`) for an XPI. Updates are
    /// matched on this, not on the Foxium id.
    #[serde(default)]
    pub upstream_id: Option<String>,
    /// The name the store uses for it: the Chrome id, or the add-on slug on
    /// addons.mozilla.org. A Gecko id is not a slug, so both are kept.
    #[serde(default)]
    pub store_key: Option<String>,
    /// A path inside the extension directory of its icon, when it has one.
    #[serde(default)]
    pub icon: Option<String>,
    /// The update the last check found, if any.
    #[serde(default)]
    pub update: Option<UpdateInfo>,
}

impl InstalledExtension {
    /// The API permissions it holds now: the required ones and the approved
    /// optional ones. Every gate uses this, never `permissions` alone.
    pub fn effective_permissions(&self) -> Vec<String> {
        permissions::Grants {
            required: self.permissions.clone(),
            granted: self.granted_permissions.clone(),
            ..Default::default()
        }
        .effective()
    }

    /// The host patterns it holds now.
    pub fn effective_host_permissions(&self) -> Vec<String> {
        permissions::Grants {
            required_origins: self.host_permissions.clone(),
            granted_origins: self.granted_host_permissions.clone(),
            ..Default::default()
        }
        .effective_origins()
    }

    /// `Name 1.0.0`, for a list row.
    pub fn title(&self) -> String {
        format!("{} {}", self.name, self.version)
    }

    /// The row's source: the store when one delivered it, otherwise the local
    /// format. This is what the manager prints, so it never claims a store for
    /// a package the user installed from a file.
    pub fn source_label(&self) -> String {
        match self.store {
            Some(store) => store.label().to_string(),
            None => self.source.label().to_string(),
        }
    }

    /// The permissions the next update would add, when one is known.
    pub fn pending_permissions(&self) -> &[String] {
        self.update
            .as_ref()
            .map(|update| update.permissions_added.as_slice())
            .unwrap_or(&[])
    }
}

/// Every installed extension.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default)]
    extensions: Vec<InstalledExtension>,
}

impl Registry {
    /// Reads `extensions.json` from the profile.
    pub fn load(profile: &Profile) -> Loaded<Self> {
        profile.load(FILE, Self::default, |_, value| {
            serde_json::from_value(value).ok()
        })
    }

    /// Writes the registry back, atomically.
    ///
    /// G5.2: a profile that is in temporary mode writes nothing, so a session
    /// can install and remove extensions without changing the saved list. The
    /// check lives here, because the installer saves the list itself as well.
    pub fn save(&self, profile: &Profile) -> io::Result<()> {
        if !profile.persists() {
            return Ok(());
        }
        profile.write(FILE, self)
    }

    pub fn all(&self) -> &[InstalledExtension] {
        &self.extensions
    }

    /// Every entry, for a change that touches all of them; see
    /// [`crate::extension_host::Extensions::refresh_warnings`].
    pub fn all_mut(&mut self) -> &mut [InstalledExtension] {
        &mut self.extensions
    }

    pub fn get(&self, id: &str) -> Option<&InstalledExtension> {
        self.extensions.iter().find(|entry| entry.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut InstalledExtension> {
        self.extensions.iter_mut().find(|entry| entry.id == id)
    }

    /// Every enabled extension, in installation order.
    pub fn enabled(&self) -> Vec<&InstalledExtension> {
        self.extensions
            .iter()
            .filter(|entry| entry.enabled && entry.compatible)
            .collect()
    }

    /// The extension with `name`, compared without case.
    pub fn find_by_name(&self, name: &str) -> Option<&InstalledExtension> {
        self.extensions
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(name))
    }

    /// Adds an entry, or says why it cannot.
    ///
    /// Nothing changes on an error. An id is unique, and so is a name: the user
    /// must remove the old extension before installing another build of it.
    pub fn insert(&mut self, extension: InstalledExtension) -> Result<(), String> {
        if self.extensions.len() >= MAX_EXTENSIONS {
            return Err(format!(
                "cannot install {}: this profile already holds {MAX_EXTENSIONS} extensions",
                extension.name
            ));
        }
        if self.get(&extension.id).is_some() {
            return Err(format!(
                "cannot install {}: its id is already used by another extension",
                extension.name
            ));
        }
        if let Some(existing) = self.find_by_name(&extension.name) {
            return Err(format!(
                "{} is already installed ({}). Remove it first.",
                existing.name,
                existing.version
            ));
        }
        self.extensions.push(extension);
        Ok(())
    }

    /// Takes an entry out. The caller removes the files.
    pub fn remove(&mut self, id: &str) -> Option<InstalledExtension> {
        let index = self.extensions.iter().position(|entry| entry.id == id)?;
        Some(self.extensions.remove(index))
    }

    /// Turns one extension on or off.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), String> {
        let entry = self
            .get_mut(id)
            .ok_or_else(|| format!("no extension with the id {id}"))?;
        entry.enabled = enabled;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.extensions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }
}

/// A counter that keeps the fallback id source different on every call.
static FALLBACK: AtomicU64 = AtomicU64::new(0);

/// 32 lowercase hex characters for a new extension.
///
/// Sixteen bytes come from `/dev/urandom`. A profile on a system without it
/// still works: the clock, the process id and a counter are mixed instead, and
/// the result only has to be unique, not secret.
pub fn new_id() -> String {
    let mut bytes = [0u8; 16];
    let read = fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    if read.is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let mut state = nanos
            ^ (u64::from(std::process::id()) << 32)
            ^ FALLBACK.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for byte in &mut bytes {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = (state & 0xff) as u8;
        }
    }
    let mut id = String::with_capacity(32);
    for byte in bytes {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

/// Where the installed copies live.
pub fn extensions_root(profile: &Profile) -> PathBuf {
    profile.path(EXTENSIONS_DIR)
}

/// Where the per-extension storage files live.
pub fn storage_dir(profile: &Profile) -> PathBuf {
    profile.path(STORAGE_DIR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::scratch;

    fn sample(name: &str) -> InstalledExtension {
        InstalledExtension {
            id: new_id(),
            name: name.to_string(),
            version: "1.0.0".into(),
            description: String::new(),
            source: InstallSource::Directory,
            directory: format!("/tmp/{name}"),
            enabled: true,
            permissions: vec!["storage".into()],
            host_permissions: Vec::new(),
            granted_permissions: Vec::new(),
            granted_host_permissions: Vec::new(),
            manifest_version: 3,
            compatible: true,
            warnings: Vec::new(),
            installed_at: 7,
            developer_mode: true,
            store: None,
            upstream_id: None,
            store_key: None,
            icon: None,
            update: None,
        }
    }

    #[test]
    fn a_new_id_is_32_hex_characters_and_every_id_differs() {
        let first = new_id();
        let second = new_id();
        assert_eq!(first.len(), 32);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(first, second);
    }

    #[test]
    fn entries_round_trip_through_the_profile() {
        let root = scratch("registry");
        let profile = Profile::open(&root).expect("profile");
        let mut registry = Registry::default();
        registry.insert(sample("Page Modifier")).expect("insert");
        registry.save(&profile).expect("save");

        let loaded = Registry::load(&profile);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.value.len(), 1);
        let entry = &loaded.value.all()[0];
        assert_eq!(entry.name, "Page Modifier");
        assert_eq!(entry.source, InstallSource::Directory);
        assert!(entry.enabled);
        assert_eq!(entry.title(), "Page Modifier 1.0.0");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_same_name_is_refused_and_nothing_changes() {
        let mut registry = Registry::default();
        registry.insert(sample("Tabs")).expect("first");
        let error = registry
            .insert(sample("Tabs"))
            .expect_err("a second copy is refused");
        assert!(error.contains("already installed"), "{error}");
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn the_name_check_ignores_case() {
        let mut registry = Registry::default();
        registry.insert(sample("Tabs")).expect("first");
        assert!(registry.insert(sample("tabs")).is_err());
        assert!(registry.find_by_name("TABS").is_some());
    }

    #[test]
    fn a_duplicate_id_is_refused() {
        let mut registry = Registry::default();
        let entry = sample("One");
        let id = entry.id.clone();
        registry.insert(entry).expect("first");
        let mut copy = sample("Two");
        copy.id = id;
        let error = registry.insert(copy).expect_err("the id is taken");
        assert!(error.contains("id"), "{error}");
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn the_extension_limit_is_enforced() {
        let mut registry = Registry::default();
        for index in 0..MAX_EXTENSIONS {
            registry
                .insert(sample(&format!("Extension {index}")))
                .expect("under the limit");
        }
        let error = registry
            .insert(sample("One too many"))
            .expect_err("the limit holds");
        assert!(error.contains(&MAX_EXTENSIONS.to_string()), "{error}");
        assert_eq!(registry.len(), MAX_EXTENSIONS);
    }

    #[test]
    fn disabling_keeps_the_entry_and_round_trips() {
        let root = scratch("registry-disable");
        let profile = Profile::open(&root).expect("profile");
        let mut registry = Registry::default();
        let entry = sample("Storage");
        let id = entry.id.clone();
        registry.insert(entry).expect("insert");

        registry.set_enabled(&id, false).expect("disable");
        registry.save(&profile).expect("save");
        let loaded = Registry::load(&profile);
        assert_eq!(loaded.value.all()[0].enabled, false);
        assert!(loaded.value.enabled().is_empty(), "a disabled extension never runs");

        registry.set_enabled(&id, true).expect("enable");
        assert_eq!(registry.enabled().len(), 1);
        assert!(registry.set_enabled("missing", true).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_takes_the_entry_out_and_keeps_the_rest() {
        let mut registry = Registry::default();
        let first = sample("First");
        let first_id = first.id.clone();
        registry.insert(first).expect("first");
        registry.insert(sample("Second")).expect("second");

        let removed = registry.remove(&first_id).expect("removed");
        assert_eq!(removed.name, "First");
        assert_eq!(registry.len(), 1);
        assert!(registry.get(&first_id).is_none());
        assert!(registry.remove(&first_id).is_none(), "removing twice is harmless");
    }

    #[test]
    fn the_profile_directories_are_the_documented_ones() {
        let root = scratch("registry-paths");
        let profile = Profile::open(&root).expect("profile");
        assert_eq!(extensions_root(&profile), root.join("extensions"));
        assert_eq!(storage_dir(&profile), root.join("extension-storage"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
