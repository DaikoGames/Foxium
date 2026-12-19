//! Persistent browser data in the Foxium profile.
//!
//! Every document is one small JSON file with an envelope:
//!
//! ```json
//! {"version": 1, "data": { ... }}
//! ```
//!
//! Three rules make the data safe:
//!
//! - **Atomic writes.** A write goes to a temporary file in the same
//!   directory, is flushed, and is renamed over the old file. A crash leaves
//!   either the old file or the new one, never half of either.
//! - **Corruption is kept.** A file that does not parse is renamed to
//!   `<name>.corrupt-<unix-time>`; the store then starts from defaults and the
//!   user is told. Nothing is deleted.
//! - **Versioned.** A newer envelope version is never overwritten. The store
//!   opens from defaults, read-only for that file, and says so.
//!
//! JSON is enough here: each store is independent, the data is small and
//! bounded (history is capped by its retention policy), and a transactional
//! database would add a second schema and a second failure mode for no gain.
//! Servo keeps its own SQLite store for site data under `servo/`; that stays
//! unchanged.

use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;

pub mod audio;
pub mod bookmarks;
pub mod downloads;
pub mod history;
pub mod newtab;
pub mod settings;
pub mod zoom;

/// The schema version written by this build.
pub const VERSION: u32 = 1;

/// Mode of a data file: owner read and write only.
const FILE_MODE: u32 = 0o600;
/// Mode of a profile directory: owner only.
const DIR_MODE: u32 = 0o700;

/// Something the user should know about a load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// The file did not parse. It was moved aside; defaults are in use.
    Corrupt { path: PathBuf, backup: PathBuf },
    /// The file was written by a newer Foxium. It is left untouched.
    Newer { path: PathBuf, version: u32 },
    /// The file had no version or an older one and was upgraded in memory.
    Migrated { path: PathBuf, from: u32 },
}

impl Notice {
    /// One sentence for the status bar or a dialog.
    pub fn message(&self) -> String {
        match self {
            Self::Corrupt { path, backup } => format!(
                "{} was damaged and was kept as {}. Foxium started from defaults.",
                name(path),
                name(backup)
            ),
            Self::Newer { path, version } => format!(
                "{} was written by a newer Foxium (version {version}). It was not changed.",
                name(path)
            ),
            Self::Migrated { path, from } => {
                format!("{} was upgraded from version {from}.", name(path))
            }
        }
    }
}

fn name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// A loaded document and the notice that came with it, if any.
#[derive(Debug)]
pub struct Loaded<T> {
    pub value: T,
    pub notice: Option<Notice>,
}

impl<T> Loaded<T> {
    fn clean(value: T) -> Self {
        Self {
            value,
            notice: None,
        }
    }
}

/// The profile directory: the only place browser data lives.
#[derive(Debug, Clone)]
pub struct Profile {
    root: PathBuf,
    /// G5.2: whether the extension list may be written. The settings switch
    /// "Keep extensions after a restart" turns this off for one session, and
    /// then every save of the list is a no-op, whichever code does it.
    persist: Cell<bool>,
}

impl Profile {
    /// Opens `root`, creating the directories G4 uses.
    ///
    /// Directories are owner-only, as `EngineConfig` already does for the
    /// profile root. `storage/` and `extensions/` are reserved: `storage/` for
    /// page data and `extensions/` for G6, which will need persistent extension
    /// installs including locally loaded unsigned ones in developer mode.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        for relative in ["", "history", "downloads", "storage", "extensions"] {
            let path = if relative.is_empty() {
                root.clone()
            } else {
                root.join(relative)
            };
            fs::create_dir_all(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(DIR_MODE))?;
        }
        Ok(Self {
            root,
            persist: Cell::new(true),
        })
    }

    /// Turns saving of the extension list on or off for this profile.
    pub fn set_persist(&self, persist: bool) {
        self.persist.set(persist);
    }

    pub fn persists(&self) -> bool {
        self.persist.get()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// Reads one versioned document.
    ///
    /// - `Ok(None)` means the file does not exist: this is a fresh profile.
    /// - `Err(notice)` means the file exists but cannot be used; the caller
    ///   starts from defaults and shows the notice.
    pub fn read_document(
        &self,
        relative: &str,
    ) -> Result<Option<(u32, serde_json::Value)>, Notice> {
        let path = self.path(relative);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                let backup = self.quarantine(&path);
                return Err(Notice::Corrupt { path, backup });
            }
        };

        let parsed: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => {
                let backup = self.quarantine(&path);
                return Err(Notice::Corrupt { path, backup });
            }
        };

        let version = parsed.get("version").and_then(|value| value.as_u64());
        let data = parsed.get("data").cloned();

        let (version, data) = match (version, data) {
            (Some(version), Some(data)) => (version as u32, data),
            // No envelope: a pre-G4 file, or another writer. Keep the content
            // as the data and let the caller migrate it.
            (None, _) => {
                if parsed.get("data").is_none() && parsed.is_object() {
                    (0, parsed.clone())
                } else {
                    let backup = self.quarantine(&path);
                    return Err(Notice::Corrupt { path, backup });
                }
            }
            _ => {
                let backup = self.quarantine(&path);
                return Err(Notice::Corrupt { path, backup });
            }
        };

        if version > VERSION {
            return Err(Notice::Newer { path, version });
        }
        if version < VERSION {
            return Ok(Some((version, data)));
        }
        Ok(Some((version, data)))
    }

    /// Reads and converts a document in one step, with the migration hook.
    ///
    /// `migrate` receives the stored version and the raw data and returns the
    /// value for this build. It runs only for an older version.
    pub fn load<T: DeserializeOwned>(
        &self,
        relative: &str,
        default: impl FnOnce() -> T,
        migrate: impl FnOnce(u32, serde_json::Value) -> Option<T>,
    ) -> Loaded<T> {
        match self.read_document(relative) {
            Ok(None) => Loaded::clean(default()),
            Ok(Some((version, value))) => {
                if version < VERSION {
                    return match migrate(version, value) {
                        Some(value) => Loaded {
                            value,
                            notice: Some(Notice::Migrated {
                                path: self.path(relative),
                                from: version,
                            }),
                        },
                        None => Loaded::clean(default()),
                    };
                }
                match serde_json::from_value(value) {
                    Ok(value) => Loaded::clean(value),
                    Err(_) => {
                        let path = self.path(relative);
                        let backup = self.quarantine(&path);
                        Loaded {
                            value: default(),
                            notice: Some(Notice::Corrupt { path, backup }),
                        }
                    }
                }
            }
            Err(notice) => Loaded {
                value: default(),
                notice: Some(notice),
            },
        }
    }

    /// Writes one versioned document atomically.
    pub fn write<T: Serialize>(&self, relative: &str, value: &T) -> io::Result<()> {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let envelope = serde_json::json!({ "version": VERSION, "data": value });
        let text = serde_json::to_vec_pretty(&envelope).map_err(io::Error::other)?;
        write_atomic(&path, &text)
    }

    /// Moves a damaged file aside and returns its new path.
    fn quarantine(&self, path: &Path) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let mut candidate = path.with_extension(format!("corrupt-{stamp}"));
        let mut counter = 1;
        while candidate.exists() {
            candidate = path.with_extension(format!("corrupt-{stamp}-{counter}"));
            counter += 1;
        }
        if fs::rename(path, &candidate).is_err() {
            // A rename can fail across devices; a copy keeps the data.
            let _ = fs::copy(path, &candidate);
        }
        candidate
    }
}

/// Writes bytes through a temporary file and a rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(FILE_MODE)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path)?;

    // The rename itself must reach the disk, or a power cut can lose it.
    if let Ok(directory) = OpenOptions::new().read(true).open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// Now, in milliseconds since the epoch. Extension alarms count in
/// milliseconds, as Chrome's do.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Now, in seconds since the epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::PathBuf;

    /// A profile root that no other test uses.
    pub fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "foxium-store-{}-{}-{name}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test").replace("::", "-")
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }
}

#[cfg(test)]
mod tests {
    use super::testing::scratch;
    use super::*;

    #[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Sample {
        name: String,
        count: u32,
    }

    #[test]
    fn a_fresh_profile_has_the_directories_and_no_documents() {
        let root = scratch("fresh");
        let profile = Profile::open(&root).expect("profile opens");

        for relative in ["", "history", "downloads", "storage", "extensions"] {
            assert!(profile.path(relative).is_dir(), "{relative} exists");
        }
        assert!(
            profile
                .read_document("settings.json")
                .expect("no notice for a missing file")
                .is_none(),
            "a fresh profile has no documents"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_directories_are_owner_only() {
        let root = scratch("modes");
        let profile = Profile::open(&root).expect("profile opens");
        for relative in ["", "history", "downloads", "storage", "extensions"] {
            let mode = std::fs::metadata(profile.path(relative))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "{relative} must be private");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_document_round_trips_through_disk() {
        let root = scratch("roundtrip");
        let profile = Profile::open(&root).expect("profile opens");

        profile
            .write(
                "settings.json",
                &Sample {
                    name: "fox".into(),
                    count: 3,
                },
            )
            .expect("write");

        let loaded: Loaded<Sample> =
            profile.load("settings.json", Sample::default, |_, _| None);
        assert!(loaded.notice.is_none());
        assert_eq!(loaded.value.name, "fox");
        assert_eq!(loaded.value.count, 3);

        // The envelope really is on disk.
        let raw = std::fs::read_to_string(profile.path("settings.json")).expect("read");
        assert!(raw.contains("\"version\": 1"), "version is written: {raw}");
        assert!(raw.contains("\"data\""), "data is wrapped: {raw}");

        let mode = std::fs::metadata(profile.path("settings.json"))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "data files are owner-only");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_damaged_document_is_kept_and_defaults_are_used() {
        let root = scratch("corrupt");
        let profile = Profile::open(&root).expect("profile opens");
        let path = profile.path("bookmarks.json");
        std::fs::write(&path, b"{ this is not json").expect("write");

        let loaded: Loaded<Sample> = profile.load("bookmarks.json", Sample::default, |_, _| None);

        match &loaded.notice {
            Some(Notice::Corrupt { backup, .. }) => {
                assert!(backup.is_file(), "the damaged file is kept");
                assert_eq!(
                    std::fs::read(backup).expect("backup reads"),
                    b"{ this is not json",
                    "the backup holds the original bytes"
                );
            }
            other => panic!("expected a corruption notice, got {other:?}"),
        }
        assert_eq!(loaded.value, Sample::default());
        assert!(!path.exists(), "the damaged file no longer blocks the store");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_newer_document_is_never_overwritten_by_a_load() {
        let root = scratch("newer");
        let profile = Profile::open(&root).expect("profile opens");
        let path = profile.path("settings.json");
        let original = br#"{"version": 99, "data": {"name": "future", "count": 1}}"#;
        std::fs::write(&path, original).expect("write");

        let loaded: Loaded<Sample> = profile.load("settings.json", Sample::default, |_, _| None);

        assert!(matches!(loaded.notice, Some(Notice::Newer { version: 99, .. })));
        assert_eq!(loaded.value, Sample::default());
        assert_eq!(
            std::fs::read(&path).expect("read"),
            original.to_vec(),
            "a newer file is left exactly as it was"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_old_document_runs_the_migration_hook() {
        let root = scratch("migrate");
        let profile = Profile::open(&root).expect("profile opens");
        std::fs::write(
            profile.path("settings.json"),
            br#"{"name": "old", "count": 7}"#,
        )
        .expect("write");

        let loaded: Loaded<Sample> = profile.load("settings.json", Sample::default, |from, value| {
            assert_eq!(from, 0);
            assert_eq!(value["name"], "old");
            Some(Sample {
                name: "migrated".into(),
                count: 7,
            })
        });

        assert!(matches!(loaded.notice, Some(Notice::Migrated { from: 0, .. })));
        assert_eq!(loaded.value.name, "migrated");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_write_leaves_no_temporary_file() {
        let root = scratch("atomic");
        let profile = Profile::open(&root).expect("profile opens");
        profile
            .write("history/history.json", &Sample::default())
            .expect("write");

        let names: Vec<String> = std::fs::read_dir(profile.path("history"))
            .expect("list")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["history.json".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_notice_always_has_a_sentence() {
        for notice in [
            Notice::Corrupt {
                path: "/p/bookmarks.json".into(),
                backup: "/p/bookmarks.corrupt-1.json".into(),
            },
            Notice::Newer {
                path: "/p/settings.json".into(),
                version: 3,
            },
            Notice::Migrated {
                path: "/p/history/history.json".into(),
                from: 0,
            },
        ] {
            let message = notice.message();
            assert!(!message.is_empty());
            assert!(message.contains("Foxium") || message.contains(".json"));
        }
    }
}
