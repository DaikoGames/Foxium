//! A small, safe ZIP reader for extension archives.
//!
//! It reads real ZIP files: the central directory is the index, and both
//! storage methods that extensions use are supported, **stored** (0) and
//! **deflate** (8). It does not support encryption, ZIP64 (entries or archives
//! over 4 GiB), multi-disk archives or checksum verification; an archive that
//! needs one of those is refused with a clear error instead of being guessed at.
//!
//! Safety is the point of this file. Every entry name is checked twice: it must
//! be a relative path without `..`, without a backslash, without a drive prefix
//! and without NUL ([`safe_relative`]), and the joined destination must still be
//! inside the extension directory before anything is created. Entry count and
//! uncompressed size are capped ([`MAX_ENTRIES`], [`MAX_TOTAL_BYTES`]) so a
//! small archive cannot fill the disk when it is decompressed.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::DeflateDecoder;

/// The most files one archive may contain.
pub const MAX_ENTRIES: usize = 4096;
/// The most uncompressed bytes one archive may contain.
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
/// The end-of-central-directory record is 22 bytes plus a comment of up to
/// 65535 bytes; the record is searched in this window at the end of the file.
const EOCD_SEARCH_BYTES: u64 = 22 + 65_535;

/// One entry as the central directory describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// What went wrong while reading an archive.
#[derive(Debug)]
pub enum ZipError {
    /// The file could not be read.
    Io(io::Error),
    /// The archive is malformed or uses an unsupported feature.
    BadArchive(String),
    /// An entry name would leave the destination directory.
    Unsafe(String),
    /// The archive has too many entries or is too large.
    TooLarge(String),
}

impl std::fmt::Display for ZipError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "cannot read the archive: {error}"),
            Self::BadArchive(message) => write!(formatter, "damaged or unsupported archive: {message}"),
            Self::Unsafe(message) => write!(formatter, "refused an unsafe entry: {message}"),
            Self::TooLarge(message) => write!(formatter, "the archive is too large: {message}"),
        }
    }
}

impl std::error::Error for ZipError {}

impl From<io::Error> for ZipError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The path of a ZIP entry, or `None` when the name is not a plain relative
/// path inside the destination.
///
/// Rejected: an empty name, an absolute path, any `..` component, a backslash
/// (a separator on Windows, so it hides a traversal from a Unix check), a drive
/// prefix (`C:`) and NUL.
pub fn safe_relative(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('\0') || name.contains('\\') {
        return None;
    }
    if name.starts_with('/') {
        return None;
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return None;
    }
    let mut path = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(path)
}

/// Lists the entries of the archive without extracting anything.
pub fn list(path: &Path) -> Result<Vec<ZipEntry>, ZipError> {
    let mut file = fs::File::open(path)?;
    let records = central_records(&mut file)?;
    Ok(records
        .into_iter()
        .map(|record| ZipEntry {
            is_dir: record.name.ends_with('/'),
            name: record.name,
            size: record.uncompressed,
        })
        .collect())
}

/// Extracts the archive into `destination` and returns the names of the files
/// that were written, in archive order.
///
/// `destination` is created if it does not exist. On an unsafe entry the call
/// stops with [`ZipError::Unsafe`]; files already written stay, because the
/// caller (the extension installer) removes the whole directory on any error.
pub fn extract(path: &Path, destination: &Path) -> Result<Vec<String>, ZipError> {
    let mut file = fs::File::open(path)?;
    let length = file.metadata()?.len();
    let records = central_records(&mut file)?;

    let total: u64 = records.iter().map(|record| record.uncompressed).sum();
    if total > MAX_TOTAL_BYTES {
        return Err(ZipError::TooLarge(format!(
            "{total} bytes uncompressed, the limit is {MAX_TOTAL_BYTES}"
        )));
    }

    fs::create_dir_all(destination)?;
    // `create_dir_all` is not enough: the path must stay inside the destination.
    let root = destination
        .canonicalize()
        .map_err(|error| ZipError::Io(io::Error::other(error)))?;

    let mut written = Vec::new();
    for record in &records {
        let relative = safe_relative(&record.name)
            .ok_or_else(|| ZipError::Unsafe(record.name.clone()))?;
        let joined = root.join(&relative);
        if !joined.starts_with(&root) {
            return Err(ZipError::Unsafe(record.name.clone()));
        }

        if record.name.ends_with('/') {
            fs::create_dir_all(&joined)?;
            continue;
        }

        if let Some(parent) = joined.parent() {
            fs::create_dir_all(parent)?;
        }
        let data = entry_data(&mut file, record, length)?;
        let mut output = fs::File::create(&joined)?;
        output.write_all(&data)?;
        output.sync_all()?;
        written.push(record.name.clone());
    }
    Ok(written)
}

/// One central-directory entry.
#[derive(Debug, Clone)]
struct CentralRecord {
    name: String,
    flags: u16,
    method: u16,
    compressed: u64,
    uncompressed: u64,
    local_offset: u64,
}

fn bad(message: impl Into<String>) -> ZipError {
    ZipError::BadArchive(message.into())
}

fn take_u16(data: &[u8], at: usize, what: &str) -> Result<u16, ZipError> {
    data.get(at..at + 2)
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
        .ok_or_else(|| bad(format!("{what} is cut short")))
}

fn take_u32(data: &[u8], at: usize, what: &str) -> Result<u32, ZipError> {
    data.get(at..at + 4)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        .ok_or_else(|| bad(format!("{what} is cut short")))
}

/// Finds the end-of-central-directory record and reads the whole central
/// directory.
fn central_records(file: &mut fs::File) -> Result<Vec<CentralRecord>, ZipError> {
    let length = file.metadata()?.len();
    if length < 22 {
        return Err(bad("the file is too short to be a ZIP archive"));
    }
    let tail_length = length.min(EOCD_SEARCH_BYTES) as usize;
    let mut tail = vec![0u8; tail_length];
    file.seek(SeekFrom::Start(length - tail_length as u64))?;
    file.read_exact(&mut tail)?;

    let mut eocd = None;
    let mut index = tail.len().saturating_sub(4);
    loop {
        if take_u32(&tail, index, "the end record")? == EOCD_SIGNATURE {
            eocd = Some(index);
            break;
        }
        if index == 0 {
            break;
        }
        index -= 1;
    }
    let eocd = eocd.ok_or_else(|| bad("there is no end-of-central-directory record"))?;

    let disk = take_u16(&tail, eocd + 4, "the disk number")?;
    let directory_disk = take_u16(&tail, eocd + 6, "the directory disk")?;
    let entries_on_disk = take_u16(&tail, eocd + 8, "the entry count")?;
    let entries = take_u16(&tail, eocd + 10, "the entry count")?;
    let directory_size = take_u32(&tail, eocd + 12, "the directory size")?;
    let directory_offset = take_u32(&tail, eocd + 16, "the directory offset")?;

    if disk != 0 || directory_disk != 0 || entries_on_disk != entries {
        return Err(bad("multi-disk archives are not supported"));
    }
    if entries == u16::MAX
        || directory_size == u32::MAX
        || directory_offset == u32::MAX
    {
        return Err(bad("ZIP64 archives are not supported"));
    }
    if usize::from(entries) > MAX_ENTRIES {
        return Err(ZipError::TooLarge(format!(
            "{} entries, the limit is {MAX_ENTRIES}",
            entries
        )));
    }

    let start = u64::from(directory_offset);
    let size = u64::from(directory_size);
    if start + size > length {
        return Err(bad("the central directory is outside the file"));
    }
    let mut directory = vec![0u8; size as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut directory)?;

    let mut records = Vec::with_capacity(usize::from(entries));
    let mut at = 0usize;
    for _ in 0..entries {
        if take_u32(&directory, at, "a central header")? != CENTRAL_SIGNATURE {
            return Err(bad("a central header has the wrong signature"));
        }
        let flags = take_u16(&directory, at + 8, "a central header")?;
        let method = take_u16(&directory, at + 10, "a central header")?;
        let compressed = u64::from(take_u32(&directory, at + 20, "a central header")?);
        let uncompressed = u64::from(take_u32(&directory, at + 24, "a central header")?);
        let name_length = usize::from(take_u16(&directory, at + 28, "a central header")?);
        let extra_length = usize::from(take_u16(&directory, at + 30, "a central header")?);
        let comment_length = usize::from(take_u16(&directory, at + 32, "a central header")?);
        let local_offset = u64::from(take_u32(&directory, at + 42, "a central header")?);
        let name = directory
            .get(at + 46..at + 46 + name_length)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .ok_or_else(|| bad("an entry name is cut short"))?;

        records.push(CentralRecord {
            name,
            flags,
            method,
            compressed,
            uncompressed,
            local_offset,
        });
        at += 46 + name_length + extra_length + comment_length;
    }
    Ok(records)
}

/// Reads and decompresses one entry.
fn entry_data(
    file: &mut fs::File,
    record: &CentralRecord,
    length: u64,
) -> Result<Vec<u8>, ZipError> {
    if record.flags & 1 != 0 {
        return Err(bad(format!("{} is encrypted", record.name)));
    }
    if record.method != 0 && record.method != 8 {
        return Err(bad(format!(
            "{} uses compression method {}, only stored (0) and deflate (8) are supported",
            record.name, record.method
        )));
    }
    if record.uncompressed > MAX_TOTAL_BYTES {
        return Err(ZipError::TooLarge(format!(
            "{} is {} bytes, the limit is {MAX_TOTAL_BYTES}",
            record.name, record.uncompressed
        )));
    }
    if record.local_offset + 30 > length {
        return Err(bad(format!("{} points past the end of the file", record.name)));
    }

    file.seek(SeekFrom::Start(record.local_offset))?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header)?;
    let signature = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if signature != LOCAL_SIGNATURE {
        return Err(bad(format!("{} has a local header with the wrong signature", record.name)));
    }
    let name_length = u64::from(u16::from_le_bytes([header[26], header[27]]));
    let extra_length = u64::from(u16::from_le_bytes([header[28], header[29]]));
    let data_start = record.local_offset + 30 + name_length + extra_length;
    if data_start + record.compressed > length {
        return Err(bad(format!("{} has data outside the file", record.name)));
    }

    file.seek(SeekFrom::Start(data_start))?;
    let mut raw = Vec::with_capacity(record.compressed.min(MAX_TOTAL_BYTES) as usize);
    Read::by_ref(file)
        .take(record.compressed)
        .read_to_end(&mut raw)?;
    if raw.len() as u64 != record.compressed {
        return Err(bad(format!("{} is cut short", record.name)));
    }

    let data = if record.method == 0 {
        raw
    } else {
        let mut decoder = DeflateDecoder::new(&raw[..]);
        let mut data = Vec::new();
        decoder
            .by_ref()
            .take(MAX_TOTAL_BYTES + 1)
            .read_to_end(&mut data)?;
        data
    };

    if data.len() as u64 > MAX_TOTAL_BYTES {
        return Err(ZipError::TooLarge(format!(
            "{} expands past the {MAX_TOTAL_BYTES} byte limit",
            record.name
        )));
    }
    if data.len() as u64 != record.uncompressed {
        return Err(bad(format!(
            "{} is {} bytes, the directory says {}",
            record.name,
            data.len(),
            record.uncompressed
        )));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// One entry of a test archive. `data` is what goes into the file: raw bytes
    /// for method 0, a deflate stream for method 8.
    struct Spec<'a> {
        name: &'a str,
        data: Vec<u8>,
        uncompressed: u64,
        method: u16,
        flags: u16,
    }

    impl<'a> Spec<'a> {
        fn stored(name: &'a str, data: &[u8]) -> Self {
            Self {
                name,
                data: data.to_vec(),
                uncompressed: data.len() as u64,
                method: 0,
                flags: 0,
            }
        }

        fn deflated(name: &'a str, data: &[u8]) -> Self {
            let mut encoder =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(data).expect("deflate");
            let compressed = encoder.finish().expect("deflate");
            Self {
                name,
                data: compressed,
                uncompressed: data.len() as u64,
                method: 8,
                flags: 0,
            }
        }
    }

    fn push_u16(out: &mut Vec<u8>, value: u16) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    /// Builds a complete ZIP archive from the specs.
    fn build(specs: &[Spec<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut directory = Vec::new();
        let mut offsets = Vec::new();
        for spec in specs {
            offsets.push(out.len() as u32);
            push_u32(&mut out, LOCAL_SIGNATURE);
            push_u16(&mut out, 20);
            push_u16(&mut out, spec.flags);
            push_u16(&mut out, spec.method);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            push_u32(&mut out, 0);
            push_u32(&mut out, spec.data.len() as u32);
            push_u32(&mut out, spec.uncompressed as u32);
            push_u16(&mut out, spec.name.len() as u16);
            push_u16(&mut out, 0);
            out.extend_from_slice(spec.name.as_bytes());
            out.extend_from_slice(&spec.data);
        }
        for (spec, offset) in specs.iter().zip(&offsets) {
            push_u32(&mut directory, CENTRAL_SIGNATURE);
            push_u16(&mut directory, 20);
            push_u16(&mut directory, 20);
            push_u16(&mut directory, spec.flags);
            push_u16(&mut directory, spec.method);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u32(&mut directory, 0);
            push_u32(&mut directory, spec.data.len() as u32);
            push_u32(&mut directory, spec.uncompressed as u32);
            push_u16(&mut directory, spec.name.len() as u16);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u32(&mut directory, 0);
            push_u32(&mut directory, *offset);
            directory.extend_from_slice(spec.name.as_bytes());
        }
        let directory_offset = out.len() as u32;
        out.extend_from_slice(&directory);
        push_u32(&mut out, EOCD_SIGNATURE);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, specs.len() as u16);
        push_u16(&mut out, specs.len() as u16);
        push_u32(&mut out, directory.len() as u32);
        push_u32(&mut out, directory_offset);
        push_u16(&mut out, 0);
        out
    }

    /// An archive that claims more entries than it has, to test the cap.
    fn claimed_entries(total: u16) -> Vec<u8> {
        let mut out = Vec::new();
        push_u32(&mut out, EOCD_SIGNATURE);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, total);
        push_u16(&mut out, total);
        push_u32(&mut out, 0);
        push_u32(&mut out, 0);
        push_u16(&mut out, 0);
        out
    }

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "foxium-zip-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("scratch directory");
        path
    }

    fn write_archive(directory: &Path, bytes: &[u8]) -> PathBuf {
        let path = directory.join("archive.zip");
        fs::write(&path, bytes).expect("write the archive");
        path
    }

    #[test]
    fn stored_entries_list_and_extract() {
        let root = scratch("stored");
        let script: &[u8] = b"document.body.dataset.loaded = '1';";
        let declared: &[u8] = br#"{"manifest_version":3}"#;
        let bytes = build(&[
            Spec::stored("manifest.json", declared),
            Spec::stored("js/content.js", script),
        ]);
        let archive = write_archive(&root, &bytes);

        let entries = list(&archive).expect("list");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "manifest.json");
        assert!(!entries[0].is_dir);
        assert_eq!(entries[1].name, "js/content.js");
        assert_eq!(entries[1].size, script.len() as u64);

        let destination = root.join("out");
        let written = extract(&archive, &destination).expect("extract");
        assert_eq!(written, vec!["manifest.json", "js/content.js"]);
        assert_eq!(
            fs::read(destination.join("manifest.json")).expect("read"),
            declared
        );
        assert_eq!(
            fs::read(destination.join("js/content.js")).expect("read"),
            script
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_deflated_entry_is_decompressed() {
        let root = scratch("deflated");
        let text = b"body { background: #123f2a; } ".repeat(40);
        let bytes = build(&[Spec::deflated("style.css", &text)]);
        let archive = write_archive(&root, &bytes);

        let entries = list(&archive).expect("list");
        assert_eq!(entries[0].size, text.len() as u64);

        let destination = root.join("out");
        extract(&archive, &destination).expect("extract");
        assert_eq!(fs::read(destination.join("style.css")).expect("read"), text);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unsafe_names_are_rejected() {
        for name in [
            "../evil.js",
            "/etc/passwd",
            "a/../../b",
            "a\\..\\b",
            "",
            "C:/windows",
            "a\0b",
        ] {
            assert!(safe_relative(name).is_none(), "{name:?} must be refused");
        }
        assert_eq!(safe_relative("a/b.js"), Some(PathBuf::from("a/b.js")));
        assert_eq!(safe_relative("./a/b.js"), Some(PathBuf::from("a/b.js")));
        assert_eq!(safe_relative("js/"), Some(PathBuf::from("js")));
    }

    #[test]
    fn a_traversing_entry_writes_nothing_outside() {
        let root = scratch("traversal");
        let bytes = build(&[
            Spec::stored("ok.js", b"1"),
            Spec::stored("../evil.js", b"2"),
        ]);
        let archive = write_archive(&root, &bytes);
        let destination = root.join("out");
        let error = extract(&archive, &destination).expect_err("must refuse");
        assert!(matches!(error, ZipError::Unsafe(_)), "{error:?}");
        assert!(!root.join("evil.js").exists(), "nothing escaped the destination");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn encryption_and_unknown_compression_are_refused() {
        let root = scratch("unsupported");
        let mut encrypted = Spec::stored("a.js", b"1");
        encrypted.flags = 1;
        let archive = write_archive(&root, &build(&[encrypted]));
        let error = extract(&archive, &root.join("out")).expect_err("encrypted");
        assert!(matches!(error, ZipError::BadArchive(_)), "{error:?}");

        let mut unknown = Spec::stored("a.js", b"1");
        unknown.method = 12;
        let archive = write_archive(&root, &build(&[unknown]));
        let error = extract(&archive, &root.join("out")).expect_err("method");
        assert!(matches!(error, ZipError::BadArchive(_)), "{error:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn too_many_entries_are_refused_before_anything_is_read() {
        let root = scratch("too-many");
        let archive = write_archive(&root, &claimed_entries(MAX_ENTRIES as u16 + 1));
        let error = list(&archive).expect_err("too many");
        assert!(matches!(error, ZipError::TooLarge(_)), "{error:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_that_is_not_a_zip_is_refused() {
        let root = scratch("not-a-zip");
        let archive = write_archive(&root, b"this is not a zip archive at all");
        // A 34-byte file has no end record signature anywhere.
        let error = list(&archive).expect_err("not a zip");
        assert!(matches!(error, ZipError::BadArchive(_)), "{error:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_entry_makes_a_directory() {
        let root = scratch("directory");
        let bytes = build(&[
            Spec::stored("js/", b""),
            Spec::stored("js/content.js", b"1"),
        ]);
        let archive = write_archive(&root, &bytes);
        let destination = root.join("out");
        let written = extract(&archive, &destination).expect("extract");
        assert_eq!(written, vec!["js/content.js"]);
        assert!(destination.join("js").is_dir());
        let _ = fs::remove_dir_all(&root);
    }
}
