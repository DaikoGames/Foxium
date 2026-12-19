//! Download records: what was downloaded, from where, and how it ended.
//!
//! The file itself is written by [`crate::download`]; this document only keeps
//! the list the user sees, so a restart shows the same downloads and never
//! claims a half-finished file is complete.

use std::io;

use serde::{Deserialize, Serialize};

use super::{Loaded, Profile, now};

/// How a download ended, or that it is still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Downloading",
            Self::Done => "Finished",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    pub fn is_finished(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// One download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: u64,
    pub name: String,
    pub url: String,
    pub path: String,
    pub received: u64,
    /// `None` when the server sent no length.
    pub total: Option<u64>,
    pub state: State,
    pub error: Option<String>,
    /// Unix seconds.
    pub started: u64,
}

impl Record {
    /// 0.0 to 1.0, or `None` when the size is not known.
    pub fn fraction(&self) -> Option<f64> {
        let total = self.total.filter(|total| *total > 0)?;
        Some((self.received as f64 / total as f64).clamp(0.0, 1.0))
    }
}

/// Every download record in the profile, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Downloads {
    next_id: u64,
    pub records: Vec<Record>,
}

impl Default for Downloads {
    fn default() -> Self {
        Self {
            next_id: 1,
            records: Vec::new(),
        }
    }
}

impl Downloads {
    pub fn load(profile: &Profile) -> Loaded<Self> {
        let mut loaded = profile.load("downloads/downloads.json", Self::default, |_, value| {
            serde_json::from_value(value).ok()
        });
        // A record left running by a crash or a power cut never finished.
        for record in &mut loaded.value.records {
            if record.state == State::Running {
                record.state = State::Failed;
                record.error = Some("Interrupted before it finished".to_string());
            }
        }
        loaded
    }

    pub fn save(&self, profile: &Profile) -> io::Result<()> {
        profile.write("downloads/downloads.json", self)
    }

    pub fn add(&mut self, name: &str, url: &str, path: &str) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.records.push(Record {
            id,
            name: name.to_string(),
            url: url.to_string(),
            path: path.to_string(),
            received: 0,
            total: None,
            state: State::Running,
            error: None,
            started: now(),
        });
        id
    }

    pub fn get(&self, id: u64) -> Option<&Record> {
        self.records.iter().find(|record| record.id == id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut Record> {
        self.records.iter_mut().find(|record| record.id == id)
    }

    pub fn progress(&mut self, id: u64, received: u64, total: Option<u64>) {
        if let Some(record) = self.get_mut(id) {
            record.received = received;
            if total.is_some() {
                record.total = total;
            }
        }
    }

    pub fn finish(&mut self, id: u64, state: State, error: Option<String>) {
        if let Some(record) = self.get_mut(id) {
            record.state = state;
            record.error = error;
            if state == State::Done {
                if let Some(total) = record.total {
                    record.received = total;
                }
            }
        }
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.records.len();
        self.records.retain(|record| record.id != id);
        self.records.len() != before
    }

    /// Removes every record that is not running. Returns how many.
    pub fn clear_finished(&mut self) -> usize {
        let before = self.records.len();
        self.records.retain(|record| !record.state.is_finished());
        before - self.records.len()
    }

    pub fn running(&self) -> usize {
        self.records
            .iter()
            .filter(|record| record.state == State::Running)
            .count()
    }
}

/// A free name in `directory` for `name`, with ` (1)`, ` (2)` before the
/// extension when the name is taken. Existing files are never overwritten.
pub fn unique_path(directory: &std::path::Path, name: &str) -> std::path::PathBuf {
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (name, None),
    };

    let mut candidate = directory.join(name);
    let mut counter = 1;
    while candidate.exists() {
        let file_name = match extension {
            Some(extension) => format!("{stem} ({counter}).{extension}"),
            None => format!("{stem} ({counter})"),
        };
        candidate = directory.join(file_name);
        counter += 1;
        if counter > 999 {
            break;
        }
    }
    candidate
}

/// A safe file name for a URL: the last path segment, or `download`.
pub fn name_from_url(url: &str) -> String {
    let path = url::Url::parse(url)
        .map(|parsed| parsed.path().to_string())
        .unwrap_or_default();
    let last = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();

    let decoded = percent_decode(last);
    let cleaned: String = decoded
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '_',
            other => other,
        })
        .collect();
    let cleaned = cleaned.trim().to_string();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "download".to_string()
    } else {
        cleaned
    }
}

/// Decodes `%XX` sequences; anything invalid stays as written.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(value) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::super::testing::scratch;
    use super::*;

    #[test]
    fn a_download_moves_from_running_to_done() {
        let mut downloads = Downloads::default();
        let id = downloads.add("file.bin", "https://example.org/file.bin", "/tmp/file.bin");
        assert_eq!(downloads.running(), 1);

        downloads.progress(id, 30, Some(100));
        let record = downloads.get(id).expect("record");
        assert_eq!(record.received, 30);
        assert_eq!(record.fraction(), Some(0.3));

        downloads.finish(id, State::Done, None);
        let record = downloads.get(id).expect("record");
        assert_eq!(record.state, State::Done);
        assert_eq!(record.received, 100, "a finished download is complete");
        assert_eq!(downloads.running(), 0);
    }

    #[test]
    fn a_failure_keeps_its_reason() {
        let mut downloads = Downloads::default();
        let id = downloads.add("file.bin", "https://example.org/", "/tmp/file.bin");
        downloads.finish(id, State::Failed, Some("HTTP 404".into()));
        assert_eq!(downloads.get(id).expect("record").error.as_deref(), Some("HTTP 404"));
    }

    #[test]
    fn records_left_running_are_marked_interrupted() {
        let root = scratch("downloads-interrupted");
        let profile = Profile::open(&root).expect("profile");

        let mut downloads = Downloads::default();
        downloads.add("big.iso", "https://example.org/big.iso", "/tmp/big.iso");
        downloads.save(&profile).expect("save");

        let loaded = Downloads::load(&profile);
        let record = &loaded.value.records[0];
        assert_eq!(record.state, State::Failed);
        assert_eq!(record.error.as_deref(), Some("Interrupted before it finished"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn records_can_be_removed_and_history_cleared() {
        let mut downloads = Downloads::default();
        let done = downloads.add("a", "https://a.example/", "/tmp/a");
        let running = downloads.add("b", "https://b.example/", "/tmp/b");
        downloads.finish(done, State::Done, None);

        assert!(downloads.remove(done));
        assert!(!downloads.remove(done));
        assert_eq!(downloads.records.len(), 1);
        assert_eq!(downloads.clear_finished(), 0, "the running one stays");
        downloads.finish(running, State::Cancelled, None);
        assert_eq!(downloads.clear_finished(), 1);
        let _ = running;
    }

    #[test]
    fn a_duplicate_name_gets_a_numbered_copy() {
        let root = scratch("downloads-names");
        std::fs::create_dir_all(&root).expect("dir");
        std::fs::write(root.join("report.pdf"), b"one").expect("write");

        let first = unique_path(&root, "report.pdf");
        assert_eq!(first.file_name().expect("name"), "report (1).pdf");

        std::fs::write(&first, b"two").expect("write");
        let second = unique_path(&root, "report.pdf");
        assert_eq!(second.file_name().expect("name"), "report (2).pdf");

        let no_extension = unique_path(&root, "LICENSE");
        assert_eq!(no_extension.file_name().expect("name"), "LICENSE");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_name_comes_from_the_url_path() {
        assert_eq!(name_from_url("https://example.org/a/b/file.txt"), "file.txt");
        assert_eq!(name_from_url("https://example.org/"), "download");
        assert_eq!(name_from_url("https://example.org"), "download");
        assert_eq!(name_from_url("https://example.org/a%20b.tar.gz"), "a b.tar.gz");
        assert_eq!(name_from_url("https://example.org/.."), "download");
        assert_eq!(name_from_url("not a url"), "download");
        assert_eq!(name_from_url("https://example.org/x?y=1"), "x");
    }
}
