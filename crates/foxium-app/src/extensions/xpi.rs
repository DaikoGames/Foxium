//! Firefox add-on packages: reading and checking an XPI.
//!
//! An XPI is a ZIP archive with `manifest.json` at its root. An add-on that is
//! distributed by addons.mozilla.org also has these files in `META-INF/`:
//!
//! - `mozilla.rsa`: a CMS (PKCS#7) signature over `mozilla.sf`, with the
//!   signing certificate inside it,
//! - `mozilla.sf`: the SHA-256 digest of `manifest.mf`, and sometimes the digest
//!   of every file as well,
//! - `manifest.mf`: the SHA-256 digest of every file in the archive.
//!
//! This module checks three things and says exactly what it checked:
//!
//! 1. the archive is a readable ZIP with a `manifest.json` at the root,
//! 2. the digests line up: the signature covers `mozilla.sf`, `mozilla.sf`
//!    names the digest of `manifest.mf`, and every digest in `manifest.mf`
//!    matches the file it names,
//! 3. the CMS signature over `mozilla.sf` is valid.
//!
//! **What it does not prove.** The signature is checked against the
//! certificate that travels inside the package, and Mozilla's root certificate
//! is a private one that is not published, so Foxium cannot build the chain to
//! it. A valid signature therefore proves that the package is unchanged since
//! it was signed by the holder of that key; it does not prove by itself that
//! Mozilla signed it. Foxium does check the *name* of the certificate's issuer,
//! which for a package from addons.mozilla.org is Mozilla's add-ons signing
//! service ([`XpiPackage::mozilla_issued`]); a name is a check, not a proof.
//! For a package that Foxium downloaded from
//! addons.mozilla.org over HTTPS, the identity of the publisher comes from the
//! HTTPS connection, and the signature then proves that the bytes did not
//! change after signing. The Extension Manager says this in one line, and the
//! [`XpiPackage::warnings`] of every package repeat it.
//!
//! The CMS check uses the system `openssl` program: writing a CMS parser is not
//! something this project should do by hand. When `openssl` is missing the
//! check cannot be made, and the caller gets [`XpiError::Unsupported`] instead
//! of an extension that looks verified but is not.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine as _;
use ring::digest::{digest, SHA256};

use crate::extensions::zip;

/// The largest XPI Foxium reads.
pub const MAX_XPI_BYTES: u64 = 200 * 1024 * 1024;
/// Where the signature lives inside the archive.
const SIGNATURE_FILE: &str = "META-INF/mozilla.rsa";
/// Where the digest of the file list lives inside the archive.
const DIGEST_FILE: &str = "META-INF/mozilla.sf";
/// Where the digest of every single file lives inside the archive.
const FILE_LIST: &str = "META-INF/manifest.mf";
/// The most file digests Foxium reads from one package.
const MAX_DIGEST_RECORDS: usize = 20_000;

/// What one XPI turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XpiPackage {
    /// The `browser_specific_settings.gecko.id` of the manifest, when it has
    /// one. This is the identity Firefox gives the add-on.
    pub gecko_id: Option<String>,
    /// True when the package carries a Mozilla signature and it verified.
    pub signed: bool,
    /// The subject of the certificate that signed the package, when there is
    /// one.
    pub signer: Option<String>,
    /// The issuer of that certificate.
    pub issuer: Option<String>,
    /// True when the issuer's name is Mozilla's add-ons signing service. This
    /// is a name check, not a chain check.
    pub mozilla_issued: bool,
    /// Everything about this package the user should know before installing
    /// it.
    pub warnings: Vec<String>,
}

/// Why a package was refused, or could not be checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XpiError {
    /// The file is not a readable ZIP archive.
    NotZip(String),
    /// The file is larger than [`MAX_XPI_BYTES`].
    TooLarge,
    /// There is no `manifest.json` at the root of the archive.
    NoManifest(String),
    /// There is a `mozilla.rsa` but no `mozilla.sf`, or the other way round.
    SignatureMissing,
    /// The signature or a digest does not match the package.
    SignatureInvalid(String),
    /// The check needs a program that is not installed.
    Unsupported(String),
    /// The file could not be read or written.
    Io(String),
}

impl std::fmt::Display for XpiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotZip(message) => write!(formatter, "not a Firefox add-on package: {message}"),
            Self::TooLarge => write!(
                formatter,
                "the package is larger than {} MB",
                MAX_XPI_BYTES / (1024 * 1024)
            ),
            Self::NoManifest(message) => {
                write!(formatter, "the package has no manifest.json at its root: {message}")
            }
            Self::SignatureMissing => write!(
                formatter,
                "the package has half a signature: {SIGNATURE_FILE} and {DIGEST_FILE} must come together"
            ),
            Self::SignatureInvalid(message) => {
                write!(formatter, "the Firefox signature does not match the package: {message}")
            }
            Self::Unsupported(message) => write!(formatter, "cannot check this package: {message}"),
            Self::Io(message) => write!(formatter, "cannot read the package: {message}"),
        }
    }
}

impl std::error::Error for XpiError {}

/// The line every package carries about the limit of the check.
const CHAIN_WARNING: &str = "The Firefox signature was checked with the certificate inside the \
package. Foxium cannot check the chain to Mozilla's root certificate, so this proves the package \
is unchanged since signing, not that Mozilla published it.";

/// Reads an XPI and checks its structure, its digests and its signature.
///
/// An unsigned package is not an error: it is returned with `signed: false` and
/// a warning, and the caller decides whether the user may install it. A package
/// whose signature is present but wrong is always an error.
pub fn validate(path: &Path) -> Result<XpiPackage, XpiError> {
    let metadata = fs::metadata(path).map_err(|error| XpiError::Io(error.to_string()))?;
    if metadata.len() > MAX_XPI_BYTES {
        return Err(XpiError::TooLarge);
    }
    let entries = zip::list(path).map_err(|error| XpiError::NotZip(error.to_string()))?;
    if !entries.iter().any(|entry| entry.name == "manifest.json" && !entry.is_dir) {
        return Err(XpiError::NoManifest(
            "the archive has no file named manifest.json at its root".into(),
        ));
    }

    let has_signature = entries.iter().any(|entry| entry.name == SIGNATURE_FILE);
    let has_digests = entries.iter().any(|entry| entry.name == DIGEST_FILE);
    if has_signature != has_digests {
        return Err(XpiError::SignatureMissing);
    }

    let scratch = Scratch::new()?;
    zip::extract(path, scratch.path()).map_err(|error| XpiError::NotZip(error.to_string()))?;

    let manifest = fs::read_to_string(scratch.path().join("manifest.json"))
        .map_err(|error| XpiError::NoManifest(error.to_string()))?;
    let gecko_id = gecko_id_of(&manifest);

    let mut warnings = Vec::new();
    let mut signed = false;
    let mut signer = None;
    let mut issuer = None;
    let mut mozilla_issued = false;
    if has_signature {
        check_digests(scratch.path(), &mut warnings)?;
        let verified = verify_in(scratch.path())?;
        signed = verified.signed;
        signer = verified.signer;
        issuer = verified.issuer;
        mozilla_issued = verified.mozilla_issued;
        if mozilla_issued {
            warnings.push(format!(
                "The signing certificate was issued by {}; the name was checked, the chain to \
                 Mozilla's root certificate was not.",
                issuer.clone().unwrap_or_default()
            ));
        }
        if scratch.path().join("META-INF/cose.sig").is_file() {
            warnings.push(
                "The package also has a newer COSE signature (META-INF/cose.sig), which this build \
                 does not check. The CMS signature was checked."
                    .into(),
            );
        }
    } else {
        warnings.push(
            "This package has no Mozilla signature. Foxium cannot prove where it came from or \
             that nobody changed it."
                .into(),
        );
    }
    warnings.push(CHAIN_WARNING.into());

    Ok(XpiPackage {
        gecko_id,
        signed,
        signer,
        issuer,
        mozilla_issued,
        warnings,
    })
}

/// Checks the Mozilla signature of an XPI without looking at its manifest.
///
/// Returns whether the signature is valid and, when it is, the subject of the
/// signing certificate.
pub fn verify_signature(path: &Path) -> Result<(bool, Option<String>), XpiError> {
    let entries = zip::list(path).map_err(|error| XpiError::NotZip(error.to_string()))?;
    let has_signature = entries.iter().any(|entry| entry.name == SIGNATURE_FILE);
    let has_digests = entries.iter().any(|entry| entry.name == DIGEST_FILE);
    if !has_signature && !has_digests {
        return Ok((false, None));
    }
    if has_signature != has_digests {
        return Err(XpiError::SignatureMissing);
    }
    let scratch = Scratch::new()?;
    zip::extract(path, scratch.path()).map_err(|error| XpiError::NotZip(error.to_string()))?;
    let verified = verify_in(scratch.path())?;
    Ok((verified.signed, verified.signer))
}

/// The `gecko.id` of a manifest, from either the modern or the old key.
fn gecko_id_of(manifest: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(manifest).ok()?;
    for key in ["browser_specific_settings", "applications"] {
        if let Some(id) = value
            .get(key)
            .and_then(|settings| settings.get("gecko"))
            .and_then(|gecko| gecko.get("id"))
            .and_then(|id| id.as_str())
        {
            let id = id.trim();
            if !id.is_empty() && id.len() <= 255 {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// One `Name: … / SHA256-Digest: …` section of a digest file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DigestRecord {
    name: String,
    /// The SHA-256 digest, already decoded. `None` when the section only has a
    /// SHA-1 digest, which this build does not check.
    sha256: Option<Vec<u8>>,
}

/// The parts of `META-INF/mozilla.sf` Foxium uses.
#[derive(Debug, Clone, Default)]
struct DigestFiles {
    /// `SHA256-Digest-Manifest`: the digest of `META-INF/manifest.mf`.
    manifest_digest: Option<Vec<u8>>,
    /// Per-file sections, which older packages put directly in the `.sf`.
    files: Vec<DigestRecord>,
}

/// Reads `META-INF/mozilla.sf`.
fn read_sf(directory: &Path) -> Result<DigestFiles, XpiError> {
    let text = read_digest_text(directory, DIGEST_FILE)?;
    let mut files = DigestFiles::default();
    for line in unfold(&text) {
        if let Some(value) = header_value(&line, "SHA256-Digest-Manifest") {
            files.manifest_digest = Some(decode_digest(value, DIGEST_FILE)?);
        }
    }
    files.files = read_sections(&unfold(&text), DIGEST_FILE)?;
    Ok(files)
}

/// Reads `META-INF/manifest.mf`, the list of file digests.
fn read_file_list(directory: &Path) -> Result<Vec<DigestRecord>, XpiError> {
    let text = read_digest_text(directory, FILE_LIST)?;
    read_sections(&unfold(&text), FILE_LIST)
}

fn read_digest_text(directory: &Path, file: &str) -> Result<String, XpiError> {
    fs::read_to_string(directory.join(file))
        .map_err(|error| XpiError::SignatureInvalid(format!("cannot read {file}: {error}")))
}

/// Joins the continuation lines of a JAR manifest: a line that starts with one
/// space continues the line before it.
fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        match line.strip_prefix(' ') {
            Some(rest) => {
                if let Some(last) = lines.last_mut() {
                    last.push_str(rest);
                }
            }
            None => lines.push(line.trim_end().to_string()),
        }
    }
    lines
}

/// `Some(value)` when `line` is the header `name: value`, with or without a
/// hyphen between `SHA` and `256`.
fn header_value<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim();
    let key_matches = key == name
        || key == name.replace("SHA256", "SHA-256")
        || key.replace("SHA256", "SHA-256") == name.replace("SHA256", "SHA-256");
    if key_matches {
        Some(value.trim())
    } else {
        None
    }
}

fn decode_digest(value: &str, file: &str) -> Result<Vec<u8>, XpiError> {
    base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .map_err(|error| {
            XpiError::SignatureInvalid(format!("a digest in {file} is not base64: {error}"))
        })
}

/// The `Name:` sections of a digest file.
fn read_sections(lines: &[String], file: &str) -> Result<Vec<DigestRecord>, XpiError> {
    let mut records: Vec<DigestRecord> = Vec::new();
    for line in lines {
        if let Some(name) = line.strip_prefix("Name:").map(str::trim) {
            if records.len() < MAX_DIGEST_RECORDS {
                records.push(DigestRecord {
                    name: name.to_string(),
                    sha256: None,
                });
            }
            continue;
        }
        let Some(value) = header_value(line, "SHA256-Digest") else {
            continue;
        };
        let decoded = decode_digest(value, file)?;
        if let Some(last) = records.last_mut() {
            last.sha256 = Some(decoded);
        }
    }
    Ok(records)
}

/// Checks the whole digest chain of an extracted package.
fn check_digests(directory: &Path, warnings: &mut Vec<String>) -> Result<(), XpiError> {
    let sf = read_sf(directory)?;
    let list_path = directory.join(FILE_LIST);
    let mut checked = 0usize;

    if let Some(expected) = &sf.manifest_digest {
        let data = fs::read(&list_path).map_err(|error| {
            XpiError::SignatureInvalid(format!(
                "{DIGEST_FILE} names the digest of {FILE_LIST}, which cannot be read: {error}"
            ))
        })?;
        if digest(&SHA256, &data).as_ref() != expected.as_slice() {
            return Err(XpiError::SignatureInvalid(format!(
                "the digest of {FILE_LIST} does not match {DIGEST_FILE}"
            )));
        }
        checked += 1;
    }

    let mut records = sf.files;
    if list_path.is_file() {
        records.extend(read_file_list(directory)?);
    }
    if records.is_empty() && checked == 0 {
        return Err(XpiError::SignatureInvalid(format!(
            "{DIGEST_FILE} and {FILE_LIST} name no digest at all"
        )));
    }

    let mut sha1_only = 0usize;
    for record in &records {
        let Some(expected) = &record.sha256 else {
            sha1_only += 1;
            continue;
        };
        if !crate::extensions::manifest::path_is_safe(&record.name) {
            return Err(XpiError::SignatureInvalid(format!(
                "a signed file has the unsafe path {:?}",
                record.name
            )));
        }
        let data = fs::read(directory.join(&record.name)).map_err(|error| {
            XpiError::SignatureInvalid(format!(
                "{} is signed but cannot be read: {error}",
                record.name
            ))
        })?;
        if digest(&SHA256, &data).as_ref() != expected.as_slice() {
            return Err(XpiError::SignatureInvalid(format!(
                "the digest of {} does not match its signature",
                record.name
            )));
        }
        checked += 1;
    }
    if sha1_only > 0 {
        warnings.push(format!(
            "{sha1_only} signed file(s) have only a SHA-1 digest, which this build does not check. \
             They are covered by the signature over {DIGEST_FILE}."
        ));
    }
    warnings.push(format!("{checked} digest(s) in the package matched."));
    Ok(())
}

/// What the signature check found.
struct Verified {
    signed: bool,
    signer: Option<String>,
    issuer: Option<String>,
    mozilla_issued: bool,
}

/// Runs the OpenSSL CMS check over an extracted package.
fn verify_in(directory: &Path) -> Result<Verified, XpiError> {
    let signature = directory.join(SIGNATURE_FILE);
    let digests = directory.join(DIGEST_FILE);
    if !signature.is_file() || !digests.is_file() {
        return Err(XpiError::SignatureMissing);
    }
    let output = Command::new("openssl")
        .arg("cms")
        .arg("-verify")
        .arg("-binary")
        .arg("-inform")
        .arg("DER")
        .arg("-in")
        .arg(&signature)
        .arg("-content")
        .arg(&digests)
        // The signature is checked against the certificate inside the
        // package; there is no chain to build, because Mozilla's root
        // certificate is not published. The reason is in the module docs.
        .arg("-noverify")
        .arg("-out")
        .arg("/dev/null")
        .output()
        .map_err(|error| {
            XpiError::Unsupported(format!(
                "the OpenSSL program is needed to check a Firefox signature and could not be \
                 started: {error}"
            ))
        })?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(XpiError::SignatureInvalid(trim(&message, 300)));
    }
    let (signer, issuer) = certificates_of(&signature);
    let mozilla_issued = issuer.as_deref().is_some_and(|issuer| {
        let lower = issuer.to_ascii_lowercase();
        lower.contains("mozilla") && lower.contains("addons.mozilla.org")
    });
    Ok(Verified {
        signed: true,
        signer,
        issuer,
        mozilla_issued,
    })
}

/// The subject and issuer of the first certificate in `mozilla.rsa`.
fn certificates_of(signature: &Path) -> (Option<String>, Option<String>) {
    let Ok(output) = Command::new("openssl")
        .arg("pkcs7")
        .arg("-inform")
        .arg("DER")
        .arg("-in")
        .arg(signature)
        .arg("-print_certs")
        .arg("-noout")
        .output()
    else {
        return (None, None);
    };
    if !output.status.success() {
        return (None, None);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let field = |prefix: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(prefix))
            .map(|value| trim(value.trim(), 200))
            .filter(|value| !value.is_empty())
    };
    (field("subject="), field("issuer="))
}

/// The first `limit` characters of `text`, on one line.
fn trim(text: &str, limit: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(limit).collect()
}

/// A temporary directory that removes itself.
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new() -> Result<Self, XpiError> {
        let unique = format!(
            "foxium-xpi-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir_all(&path).map_err(|error| XpiError::Io(error.to_string()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl From<io::Error> for XpiError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A fresh directory for one test.
    fn scratch(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "foxium-xpi-test-{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("a temporary directory");
        path
    }

    /// Builds a ZIP with stored (uncompressed) entries. The reader does not
    /// check CRC-32, so the field stays zero.
    fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in files {
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let directory_offset = out.len() as u32;
        let directory_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&directory_size.to_le_bytes());
        out.extend_from_slice(&directory_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn manifest_with_id(id: &str) -> String {
        format!(
            r#"{{"manifest_version":2,"name":"Test","version":"1.0","browser_specific_settings":{{"gecko":{{"id":"{id}"}}}}}}"#
        )
    }

    /// The SHA-256 digest of `data`, base64, as `mozilla.sf` writes it.
    fn digest_base64(data: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(digest(&SHA256, data).as_ref())
    }

    /// Everything a signed test package needs: the archive, a signature over
    /// its `.sf`, and the certificate. `None` when OpenSSL is not installed.
    fn signed_package(name: &str, manifest: &str, content_js: &str) -> Option<PathBuf> {
        if Command::new("openssl").arg("version").output().is_err() {
            return None;
        }
        let root = scratch(name);
        let key = root.join("key.pem");
        let cert = root.join("cert.pem");
        let status = Command::new("openssl")
            .args([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout",
            ])
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .args(["-days", "1", "-subj", "/CN=Test AMO Signer/O=Add-ons Test"])
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        assert!(status.success(), "openssl must create a test certificate");

        let digests = format!(
            "Signature-Version: 1.0\r\n\r\nName: manifest.json\r\nSHA-256-Digest: {}\r\n\r\nName: content.js\r\nSHA-256-Digest: {}\r\n",
            digest_base64(manifest.as_bytes()),
            digest_base64(content_js.as_bytes())
        );
        let sf_path = root.join("mozilla.sf");
        fs::write(&sf_path, &digests).expect("write the digest file");

        let signature = root.join("mozilla.rsa");
        let status = Command::new("openssl")
            .args(["cms", "-sign", "-binary", "-md", "sha256", "-in"])
            .arg(&sf_path)
            .arg("-signer")
            .arg(&cert)
            .arg("-inkey")
            .arg(&key)
            .args(["-outform", "DER", "-out"])
            .arg(&signature)
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        assert!(status.success(), "openssl must sign the digest file");

        let signature_bytes = fs::read(&signature).expect("read the signature");
        let package = root.join("add-on.xpi");
        fs::write(
            &package,
            zip_bytes(&[
                ("manifest.json", manifest.as_bytes()),
                ("content.js", content_js.as_bytes()),
                (DIGEST_FILE, digests.as_bytes()),
                (SIGNATURE_FILE, &signature_bytes),
            ]),
        )
        .expect("write the package");
        Some(package)
    }

    #[test]
    fn an_unsigned_package_is_reported_as_unsigned() {
        let root = scratch("unsigned");
        let path = root.join("plain.xpi");
        fs::write(
            &path,
            zip_bytes(&[
                ("manifest.json", manifest_with_id("plain@example.com").as_bytes()),
                ("content.js", b"document.title = 'plain';"),
            ]),
        )
        .expect("write the package");

        let package = validate(&path).expect("an unsigned XPI is readable");
        assert!(!package.signed);
        assert_eq!(package.gecko_id.as_deref(), Some("plain@example.com"));
        assert_eq!(package.signer, None);
        assert!(
            package
                .warnings
                .iter()
                .any(|warning| warning.contains("no Mozilla signature")),
            "warnings: {:?}",
            package.warnings
        );
        assert!(
            package
                .warnings
                .iter()
                .any(|warning| warning.contains("root certificate")),
            "the chain warning must be present"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_signed_package_verifies_and_names_its_signer() {
        let Some(path) = signed_package(
            "signed",
            &manifest_with_id("signed@example.com"),
            "document.title = 'signed';",
        ) else {
            eprintln!("skipped: no openssl");
            return;
        };
        let package = validate(&path).expect("the signed package is valid");
        assert!(package.signed, "the signature must verify");
        assert_eq!(package.gecko_id.as_deref(), Some("signed@example.com"));
        let signer = package.signer.clone().expect("a signer is reported");
        assert!(signer.contains("Test AMO Signer"), "signer: {signer}");
        assert!(package
            .warnings
            .iter()
            .any(|warning| warning.contains("root certificate")));
        if let Some(root) = path.parent() {
            fs::remove_dir_all(root).ok();
        }
    }

    #[test]
    fn a_changed_file_after_signing_is_refused() {
        let Some(path) = signed_package(
            "tampered",
            &manifest_with_id("tampered@example.com"),
            "document.title = 'signed';",
        ) else {
            eprintln!("skipped: no openssl");
            return;
        };
        let root = path.parent().expect("a parent").to_path_buf();
        let signature = fs::read(root.join("mozilla.rsa")).expect("the signature");
        let digests = fs::read(root.join("mozilla.sf")).expect("the digests");
        let changed = manifest_with_id("tampered@example.com").replace("1.0", "9.9");
        fs::write(
            &path,
            zip_bytes(&[
                ("manifest.json", changed.as_bytes()),
                ("content.js", b"document.title = 'signed';"),
                (DIGEST_FILE, &digests),
                (SIGNATURE_FILE, &signature),
            ]),
        )
        .expect("write the changed package");

        let error = validate(&path).expect_err("a changed file must be refused");
        assert!(
            matches!(error, XpiError::SignatureInvalid(_)),
            "error: {error:?}"
        );
        assert!(error.to_string().contains("manifest.json"), "{error}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_corrupt_signature_is_refused() {
        let Some(path) = signed_package(
            "corrupt",
            &manifest_with_id("corrupt@example.com"),
            "document.title = 'signed';",
        ) else {
            eprintln!("skipped: no openssl");
            return;
        };
        let root = path.parent().expect("a parent").to_path_buf();
        let mut signature = fs::read(root.join("mozilla.rsa")).expect("the signature");
        let last = signature.len() - 1;
        signature[last] ^= 0x5a;
        let digests = fs::read(root.join("mozilla.sf")).expect("the digests");
        fs::write(
            &path,
            zip_bytes(&[
                ("manifest.json", manifest_with_id("corrupt@example.com").as_bytes()),
                ("content.js", b"document.title = 'signed';"),
                (DIGEST_FILE, &digests),
                (SIGNATURE_FILE, &signature),
            ]),
        )
        .expect("write the package");

        let error = validate(&path).expect_err("a bad signature must be refused");
        assert!(
            matches!(error, XpiError::SignatureInvalid(_)),
            "error: {error:?}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn half_a_signature_is_refused() {
        let root = scratch("half");
        let path = root.join("half.xpi");
        fs::write(
            &path,
            zip_bytes(&[
                ("manifest.json", manifest_with_id("half@example.com").as_bytes()),
                (DIGEST_FILE, b"Signature-Version: 1.0\r\n"),
            ]),
        )
        .expect("write the package");
        assert_eq!(
            validate(&path).expect_err("half a signature is an error"),
            XpiError::SignatureMissing
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_package_without_a_root_manifest_is_refused() {
        let root = scratch("no-manifest");
        let path = root.join("nested.xpi");
        fs::write(
            &path,
            zip_bytes(&[("addon/manifest.json", b"{\"manifest_version\":2}")]),
        )
        .expect("write the package");
        let error = validate(&path).expect_err("a nested manifest is not a package");
        assert!(matches!(error, XpiError::NoManifest(_)), "error: {error:?}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_file_that_is_not_a_zip_is_refused() {
        let root = scratch("not-zip");
        let path = root.join("text.xpi");
        fs::write(&path, b"this is not an archive at all").expect("write the file");
        let error = validate(&path).expect_err("a text file is not a package");
        assert!(matches!(error, XpiError::NotZip(_)), "error: {error:?}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_unsafe_entry_is_refused() {
        let root = scratch("unsafe");
        let path = root.join("unsafe.xpi");
        fs::write(
            &path,
            zip_bytes(&[
                ("manifest.json", manifest_with_id("unsafe@example.com").as_bytes()),
                ("../evil.js", b"alert(1)"),
            ]),
        )
        .expect("write the package");
        let error = validate(&path).expect_err("a traversal entry is refused");
        assert!(matches!(error, XpiError::NotZip(_)), "error: {error:?}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_gecko_id_is_read_from_either_key() {
        assert_eq!(
            gecko_id_of(r#"{"browser_specific_settings":{"gecko":{"id":"a@b"}}}"#).as_deref(),
            Some("a@b")
        );
        assert_eq!(
            gecko_id_of(r#"{"applications":{"gecko":{"id":"old@b"}}}"#).as_deref(),
            Some("old@b")
        );
        assert_eq!(gecko_id_of(r#"{"name":"no id"}"#), None);
        assert_eq!(
            gecko_id_of(r#"{"browser_specific_settings":{"gecko":{"id":"  "}}}"#),
            None
        );
    }

    #[test]
    fn digests_are_read_from_both_files() {
        let root = scratch("digests");
        fs::create_dir_all(root.join("META-INF")).expect("META-INF");
        fs::write(
            root.join(DIGEST_FILE),
            format!(
                "Signature-Version: 1.0\r\nSHA1-Digest-Manifest: abcdef\r\nSHA256-Digest-Manifest: {}\r\n\r\nName: manifest.json\r\nSHA256-Digest: {}\r\n",
                digest_base64(b"whole"),
                digest_base64(b"manifest")
            ),
        )
        .expect("write the signature file");
        let sf = read_sf(&root).expect("the signature file reads");
        assert_eq!(
            sf.manifest_digest,
            Some(digest(&SHA256, b"whole").as_ref().to_vec())
        );
        assert_eq!(sf.files.len(), 1);
        assert_eq!(sf.files[0].name, "manifest.json");
        assert!(sf.files[0].sha256.is_some());

        fs::write(
            root.join(FILE_LIST),
            "Manifest-Version: 1.0\r\n\r\nName: old.js\r\nDigest-Algorithms: SHA1 SHA256\r\nSHA1-Digest: abcdef\r\nSHA256-Digest: aGVsbG8=\r\n",
        )
        .expect("write the file list");
        let records = read_file_list(&root).expect("the file list reads");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "old.js");
        assert_eq!(records[0].sha256.as_deref(), Some(b"hello".as_slice()));
        fs::remove_dir_all(&root).ok();
    }

    /// Checks a real add-on that the user downloaded from addons.mozilla.org.
    /// Run it with
    /// `FOXIUM_XPI_FIXTURE=/path/to/addon.xpi cargo test --bin foxium -- --ignored real_store`.
    /// It is ignored by default because no package from a store belongs in the
    /// repository.
    #[test]
    #[ignore = "needs FOXIUM_XPI_FIXTURE, a real add-on from addons.mozilla.org"]
    fn a_real_store_package_verifies() {
        let path = std::env::var("FOXIUM_XPI_FIXTURE")
            .expect("set FOXIUM_XPI_FIXTURE to an XPI from addons.mozilla.org");
        let package = validate(Path::new(&path)).expect("the real package must be valid");
        assert!(package.signed, "a store package is signed");
        assert!(
            package.mozilla_issued,
            "issuer: {:?}",
            package.issuer
        );
        let issuer = package.issuer.clone().unwrap_or_default();
        assert!(issuer.contains("addons.mozilla.org"), "issuer: {issuer}");
        assert!(package.signer.is_some(), "a signer is reported");
        assert!(package.gecko_id.is_some(), "a gecko id is reported");
        assert!(
            package
                .warnings
                .iter()
                .any(|warning| warning.contains("digest(s) in the package matched")),
            "warnings: {:?}",
            package.warnings
        );
        eprintln!(
            "{} signed by {:?} issued by {issuer}",
            package.gecko_id.unwrap_or_default(),
            package.signer
        );
    }

    #[test]
    fn a_long_header_line_is_unfolded() {
        let lines = unfold("Name: a.js\nSHA256-Digest: abc\n def\n\nName: b.js\n");
        assert_eq!(lines[1], "SHA256-Digest: abcdef");
        assert_eq!(lines.len(), 4, "lines: {lines:?}");
    }
}
