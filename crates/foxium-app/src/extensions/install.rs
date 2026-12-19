//! Installing an extension from a local directory or a ZIP archive.
//!
//! An install is a copy, never a link: the extension keeps working when the
//! folder the user picked is moved or deleted. The steps are the same for both
//! sources:
//!
//! 1. read and validate `manifest.json` ([`super::manifest`]),
//! 2. reserve a profile directory for the new id and record the entry
//!    ([`Registry::insert`]) — this is where a duplicate name is refused, before
//!    anything is written,
//! 3. copy the files with bounds on count and size, skipping symlinks so a link
//!    cannot pull in a file from outside the extension,
//! 4. save the registry. Any failure undoes steps 2 and 3, so the profile never
//!    keeps half an extension.
//!
//! A ZIP archive is unpacked into `extensions/.staging-<id>` first
//! ([`super::zip`] checks every entry name), and the staging directory is
//! removed whatever happens.
//!
//! Local extensions are unsigned. Foxium installs them only in Developer Mode,
//! where the user has seen the warning and the permissions.

use std::fs;
use std::path::{Path, PathBuf};

use super::manifest::{self, Manifest};
use super::registry::{
    self, extensions_root, storage_dir, InstallSource, InstalledExtension, Registry,
};
use super::store::Store;
use super::{crx, version, xpi, zip};
use crate::store::Profile;

/// The most files one extension may hold.
pub const MAX_FILES: usize = 4096;
/// The most bytes one extension may hold once it is unpacked.
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The most bytes one package file may hold. Real store packages are far
/// smaller; the cap is here so a bad download cannot fill the disk.
pub const MAX_PACKAGE_BYTES: u64 = 200 * 1024 * 1024;

/// Installs the extension in `source`, a directory that holds `manifest.json`.
pub fn install_from_directory(
    registry: &mut Registry,
    profile: &Profile,
    source: &Path,
    developer_mode: bool,
) -> Result<InstalledExtension, String> {
    require_developer_mode(developer_mode)?;
    let source = source
        .canonicalize()
        .map_err(|error| format!("cannot open {}: {error}", source.display()))?;
    if !source.is_dir() {
        return Err(format!("{} is not a folder", source.display()));
    }
    let manifest = manifest::read_from(&source).map_err(|error| error.to_string())?;
    install_root(
        registry,
        profile,
        &source,
        &manifest,
        InstallSource::Directory,
        developer_mode,
    )
}

/// Installs the extension in a ZIP archive.
pub fn install_from_zip(
    registry: &mut Registry,
    profile: &Profile,
    archive: &Path,
    developer_mode: bool,
) -> Result<InstalledExtension, String> {
    require_developer_mode(developer_mode)?;
    let named_zip = archive
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|name| name.ends_with(".zip"));
    if !named_zip {
        return Err(format!(
            "{} is not a ZIP archive (the name must end in .zip)",
            archive.display()
        ));
    }
    let base = extensions_root(profile);
    fs::create_dir_all(&base).map_err(|error| format!("cannot use {}: {error}", base.display()))?;
    let staging = base.join(format!(".staging-{}", registry::new_id()));
    let result = install_from_archive(registry, profile, archive, &staging, developer_mode);
    // The staging directory never survives, on success or failure.
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Installs a package file whose format is decided by its contents.
///
/// - A CRX3 package (magic `Cr24`) is verified against its own signature and
///   keeps the Chrome id it carries.
/// - An XPI package (a ZIP with `META-INF/mozilla.rsa`) has its Mozilla
///   signature checked; without one it needs Developer Mode, exactly like a
///   local folder.
/// - Anything else ending in `.zip` goes through the G5 ZIP path.
///
/// Nothing is copied before the package is verified and its manifest parsed.
pub fn install_package(
    registry: &mut Registry,
    profile: &Profile,
    package: &Path,
    developer_mode: bool,
) -> Result<InstalledExtension, String> {
    let name = package
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let head = read_head(package)?;
    if head == *b"Cr24" || name.ends_with(".crx") {
        let bytes = read_package(package)?;
        return install_crx_bytes(registry, profile, &bytes, None);
    }
    if name.ends_with(".xpi") || zip::list(package).is_ok_and(|entries| {
        entries
            .iter()
            .any(|entry| entry.name.eq_ignore_ascii_case("META-INF/mozilla.rsa"))
    }) {
        return install_xpi_file(registry, profile, package, developer_mode, None);
    }
    if name.ends_with(".zip") {
        return install_from_zip(registry, profile, package, developer_mode);
    }
    Err(format!(
        "{} is not a CRX, XPI or ZIP package",
        package.display()
    ))
}

/// Installs a CRX3 package that already sits in memory, as a store download
/// does. The signature is checked before anything is written.
pub fn install_crx_bytes(
    registry: &mut Registry,
    profile: &Profile,
    bytes: &[u8],
    store: Option<Store>,
) -> Result<InstalledExtension, String> {
    let package = crx::parse(bytes).map_err(|error| format!("the CRX package is refused: {error}"))?;
    let staging = staging_dir(profile)?;
    let result = (|| {
        let archive = staging.join("package.zip");
        fs::write(&archive, &package.zip)
            .map_err(|error| format!("cannot unpack the CRX: {error}"))?;
        let unpacked = staging.join("unpacked");
        zip::extract(&archive, &unpacked).map_err(|error| error.to_string())?;
        let root = manifest_root(&unpacked)?;
        let manifest = manifest::read_from(&root).map_err(|error| error.to_string())?;
        finish_install(
            registry,
            profile,
            &root,
            &manifest,
            InstallSource::Crx,
            package.id.clone(),
            store,
            Some(package.id.clone()),
            false,
            Vec::new(),
        )
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Installs an XPI package from a file.
///
/// A signed package installs without Developer Mode. An unsigned one does not:
/// Mozilla signs every add-on it distributes, so a package without a signature
/// is not something the store ever produced.
pub fn install_xpi_file(
    registry: &mut Registry,
    profile: &Profile,
    path: &Path,
    developer_mode: bool,
    store: Option<Store>,
) -> Result<InstalledExtension, String> {
    check_size(path)?;
    let package = xpi::validate(path).map_err(|error| format!("the XPI package is refused: {error}"))?;
    if !package.signed && !developer_mode {
        return Err(
            "This XPI has no Mozilla signature, so Foxium cannot verify it. Turn on Developer \
             Mode to install it, and review the permissions it asks for."
                .to_string(),
        );
    }
    let mut warnings = package.warnings.clone();
    if !package.signed {
        warnings.push(
            "Unsigned XPI: Foxium verified nothing about this package beyond its structure."
                .to_string(),
        );
    }
    if !package.mozilla_issued {
        warnings.push(
            "The signer certificate is not Mozilla's add-on signing certificate; the signature \
             proves the package is unchanged, not that Mozilla reviewed it."
                .to_string(),
        );
    }
    let id = package
        .gecko_id
        .as_deref()
        .map(|gecko| stable_id("xpi", gecko))
        .unwrap_or_else(registry::new_id);

    let staging = staging_dir(profile)?;
    let result = (|| {
        let unpacked = staging.join("unpacked");
        zip::extract(path, &unpacked).map_err(|error| error.to_string())?;
        let root = manifest_root(&unpacked)?;
        let manifest = manifest::read_from(&root).map_err(|error| error.to_string())?;
        finish_install(
            registry,
            profile,
            &root,
            &manifest,
            InstallSource::Xpi,
            id.clone(),
            store,
            package.gecko_id.clone(),
            !package.signed,
            warnings,
        )
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

/// What a package says about itself, without installing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInspection {
    pub name: String,
    pub version: String,
    pub permissions: Vec<String>,
    pub host_permissions: Vec<String>,
}

/// Reads the manifest of a CRX, XPI or ZIP package and verifies its signature.
///
/// This is what an update needs before it replaces anything: the version to
/// compare, and the permissions to ask the user about.
pub fn inspect(package: &Path) -> Result<PackageInspection, String> {
    check_size(package)?;
    let head = read_head(package)?;
    // Inspecting never writes into the profile: a package is not installed yet.
    let staging = std::env::temp_dir().join(format!("foxium-inspect-{}", registry::new_id()));
    fs::create_dir_all(&staging)
        .map_err(|error| format!("cannot create a temporary directory: {error}"))?;
    let result = (|| {
        let unpacked = staging.join("unpacked");
        if head == *b"Cr24" {
            let bytes = read_package(package)?;
            let parsed = crx::parse(&bytes).map_err(|error| format!("the CRX package is refused: {error}"))?;
            let archive = staging.join("package.zip");
            fs::write(&archive, &parsed.zip).map_err(|error| format!("cannot unpack the CRX: {error}"))?;
            zip::extract(&archive, &unpacked).map_err(|error| error.to_string())?;
        } else {
            zip::extract(package, &unpacked).map_err(|error| error.to_string())?;
        }
        let root = manifest_root(&unpacked)?;
        let manifest = manifest::read_from(&root).map_err(|error| error.to_string())?;
        Ok(PackageInspection {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            permissions: manifest.permissions.clone(),
            host_permissions: manifest.host_permissions.clone(),
        })
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Replaces an installed extension with a newer, verified package of the same
/// identity. The stored data of the extension is not touched, and the old
/// files are kept until the new ones are in place.
pub fn upgrade(
    registry: &mut Registry,
    profile: &Profile,
    id: &str,
    package: &Path,
) -> Result<InstalledExtension, String> {
    let current = registry
        .get(id)
        .cloned()
        .ok_or_else(|| format!("no extension with the id {id} is installed"))?;
    check_size(package)?;
    let head = read_head(package)?;
    let staging = staging_dir(profile)?;
    let result = (|| {
        let (root, manifest, upstream) = if head == *b"Cr24" {
            let bytes = read_package(package)?;
            let parsed =
                crx::parse(&bytes).map_err(|error| format!("the update is refused: {error}"))?;
            if current.upstream_id.as_deref() != Some(parsed.id.as_str()) {
                return Err(
                    "the update carries a different Chrome id; Foxium keeps the installed \
                     extension as it is"
                        .to_string(),
                );
            }
            let archive = staging.join("package.zip");
            fs::write(&archive, &parsed.zip)
                .map_err(|error| format!("cannot unpack the update: {error}"))?;
            let unpacked = staging.join("unpacked");
            zip::extract(&archive, &unpacked).map_err(|error| error.to_string())?;
            let root = manifest_root(&unpacked)?;
            let manifest = manifest::read_from(&root).map_err(|error| error.to_string())?;
            (root, manifest, Some(parsed.id))
        } else {
            let parsed =
                xpi::validate(package).map_err(|error| format!("the update is refused: {error}"))?;
            if !parsed.signed {
                return Err(
                    "the update has no Mozilla signature, so Foxium will not install it".to_string(),
                );
            }
            if current.upstream_id != parsed.gecko_id {
                return Err(
                    "the update is for a different Firefox add-on; Foxium keeps the installed \
                     one"
                        .to_string(),
                );
            }
            let unpacked = staging.join("unpacked");
            zip::extract(package, &unpacked).map_err(|error| error.to_string())?;
            let root = manifest_root(&unpacked)?;
            let manifest = manifest::read_from(&root).map_err(|error| error.to_string())?;
            (root, manifest, parsed.gecko_id.clone())
        };
        replace_installed(registry, profile, id, &current, &root, &manifest, upstream)
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Removes an installed extension: its entry, its files and its storage.
pub fn remove(registry: &mut Registry, profile: &Profile, id: &str) -> Result<(), String> {
    let entry = registry
        .remove(id)
        .ok_or_else(|| format!("no extension with the id {id} is installed"))?;

    let base = extensions_root(profile);
    if let (Ok(base), Ok(directory)) = (base.canonicalize(), Path::new(&entry.directory).canonicalize()) {
        if directory != base && directory.starts_with(&base) {
            if let Err(error) = fs::remove_dir_all(&directory) {
                // The entry is gone already; say so instead of pretending the
                // files went with it.
                let _ = registry.save(profile);
                return Err(format!(
                    "the extension list was updated but {} could not be removed: {error}",
                    directory.display()
                ));
            }
        }
    }

    // Stored data belongs to the removed extension alone; it must not be left
    // for a future extension to read.
    let _ = fs::remove_file(storage_dir(profile).join(format!("{id}.json")));

    registry
        .save(profile)
        .map_err(|error| format!("cannot save the extension list: {error}"))
}

/// A local extension needs an explicit Developer Mode decision.
fn require_developer_mode(developer_mode: bool) -> Result<(), String> {
    if developer_mode {
        return Ok(());
    }
    Err(
        "This extension is unsigned, so Foxium has not verified it. Turn on Developer Mode to install \
         local extensions, and review the permissions it asks for."
            .to_string(),
    )
}

/// Unpacks `archive` into `staging`, finds the manifest and installs that
/// directory.
fn install_from_archive(
    registry: &mut Registry,
    profile: &Profile,
    archive: &Path,
    staging: &Path,
    developer_mode: bool,
) -> Result<InstalledExtension, String> {
    zip::extract(archive, staging).map_err(|error| error.to_string())?;
    let root = manifest_root(staging)?;
    let manifest = manifest::read_from(&root).map_err(|error| error.to_string())?;
    install_root(
        registry,
        profile,
        &root,
        &manifest,
        InstallSource::Zip,
        developer_mode,
    )
}

/// The directory that holds `manifest.json`: the unpacked root, or the one
/// folder an archive wrapped it in (as most ZIP exports do).
fn manifest_root(staging: &Path) -> Result<PathBuf, String> {
    if staging.join("manifest.json").is_file() {
        return Ok(staging.to_path_buf());
    }
    let mut directories = Vec::new();
    let entries = fs::read_dir(staging)
        .map_err(|error| format!("cannot read the unpacked archive: {error}"))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read the unpacked archive: {error}"))?;
        if entry
            .file_type()
            .map(|kind| kind.is_dir())
            .unwrap_or(false)
        {
            directories.push(entry.path());
        }
    }
    if directories.len() == 1 && directories[0].join("manifest.json").is_file() {
        return Ok(directories.remove(0));
    }
    Err("the archive has no manifest.json at its root or in a single top-level folder".to_string())
}

/// Copies `source` into a new profile directory and records it.
fn install_root(
    registry: &mut Registry,
    profile: &Profile,
    source: &Path,
    manifest: &Manifest,
    install_source: InstallSource,
    developer_mode: bool,
) -> Result<InstalledExtension, String> {
    finish_install(
        registry,
        profile,
        source,
        manifest,
        install_source,
        registry::new_id(),
        None,
        None,
        developer_mode,
        Vec::new(),
    )
}

/// Copies a verified package into the profile and records it under `id`.
///
/// The entry goes in first, so a duplicate name or id is refused before a byte
/// is copied; every later error removes what was written.
#[allow(clippy::too_many_arguments)]
fn finish_install(
    registry: &mut Registry,
    profile: &Profile,
    source: &Path,
    manifest: &Manifest,
    install_source: InstallSource,
    id: String,
    store: Option<Store>,
    upstream_id: Option<String>,
    developer_mode: bool,
    extra_warnings: Vec<String>,
) -> Result<InstalledExtension, String> {
    let base = extensions_root(profile);
    fs::create_dir_all(&base).map_err(|error| format!("cannot use {}: {error}", base.display()))?;
    let base = base.canonicalize().unwrap_or(base);

    let directory = base.join(&id);
    if directory.starts_with(source) {
        return Err(
            "choose the extension's own folder; the extensions folder itself cannot be installed"
                .to_string(),
        );
    }
    if registry.get(&id).is_some() {
        return Err(format!(
            "{} is already installed with the id {id}. Remove it first.",
            manifest.name
        ));
    }

    let (compatible, mut warnings) = manifest::compatible(manifest);
    warnings.extend(extra_warnings);
    let entry = InstalledExtension {
        id: id.clone(),
        name: manifest.name.trim().to_string(),
        version: manifest.version.clone(),
        description: manifest.description.clone().unwrap_or_default(),
        source: install_source,
        directory: directory.to_string_lossy().into_owned(),
        enabled: true,
        permissions: manifest.permissions.clone(),
        host_permissions: manifest.host_permissions.clone(),
        granted_permissions: Vec::new(),
        granted_host_permissions: Vec::new(),
        manifest_version: manifest.manifest_version,
        compatible,
        warnings,
        installed_at: crate::store::now(),
        developer_mode,
        // For a CRX the store key is the Chrome id, which is also the upstream
        // id. A Firefox package needs the add-on slug instead, and the caller
        // sets it once the entry exists.
        store_key: if store.is_some() {
            upstream_id.clone()
        } else {
            None
        },
        store,
        upstream_id,
        icon: icon_path(manifest),
        update: None,
    };

    registry.insert(entry.clone())?;

    let copied = copy_tree(source, &directory, &mut Budget::default());
    if let Err(error) = copied {
        let _ = fs::remove_dir_all(&directory);
        registry.remove(&id);
        return Err(error);
    }
    if let Err(error) = registry.save(profile) {
        let _ = fs::remove_dir_all(&directory);
        registry.remove(&id);
        return Err(format!("cannot save the extension list: {error}"));
    }
    Ok(entry)
}

/// Swaps the files of an installed extension for the verified ones of a newer
/// package, keeping its id, its stored data and its place in the list.
fn replace_installed(
    registry: &mut Registry,
    profile: &Profile,
    id: &str,
    current: &InstalledExtension,
    source: &Path,
    manifest: &Manifest,
    upstream_id: Option<String>,
) -> Result<InstalledExtension, String> {
    if !version::is_newer(&manifest.version, &current.version) {
        return Err(format!(
            "{} {} is not newer than the installed {}",
            manifest.name, manifest.version, current.version
        ));
    }
    let base = extensions_root(profile);
    let base = base.canonicalize().unwrap_or(base);
    let target = PathBuf::from(&current.directory);
    let target = target.canonicalize().unwrap_or(target);
    if !target.starts_with(&base) || target == base {
        return Err(
            "this extension does not live in the profile, so Foxium will not replace its files"
                .to_string(),
        );
    }
    let fresh = base.join(format!(".new-{id}"));
    let old = base.join(format!(".old-{id}"));
    let _ = fs::remove_dir_all(&fresh);
    copy_tree(source, &fresh, &mut Budget::default())?;
    let _ = fs::remove_dir_all(&old);
    if let Err(error) = fs::rename(&target, &old) {
        let _ = fs::remove_dir_all(&fresh);
        return Err(format!("cannot replace the extension files: {error}"));
    }
    if let Err(error) = fs::rename(&fresh, &target) {
        let _ = fs::rename(&old, &target);
        let _ = fs::remove_dir_all(&fresh);
        return Err(format!("cannot put the new files in place: {error}"));
    }
    let _ = fs::remove_dir_all(&old);

    let (compatible, warnings) = manifest::compatible(manifest);
    let updated = {
        let entry = registry
            .get_mut(id)
            .ok_or_else(|| format!("no extension with the id {id} is installed"))?;
        entry.name = manifest.name.trim().to_string();
        entry.version = manifest.version.clone();
        entry.description = manifest.description.clone().unwrap_or_default();
        entry.permissions = manifest.permissions.clone();
        entry.host_permissions = manifest.host_permissions.clone();
        // G6.5: an approval stays only while the new manifest still offers
        // that permission as optional. One it no longer offers is dropped. A
        // permission the user approved is never widened by an update.
        let optional = manifest.optional_permissions.clone();
        entry
            .granted_permissions
            .retain(|name| optional.iter().any(|offered| offered == name));
        let optional_origins = manifest.optional_host_permissions.clone();
        entry
            .granted_host_permissions
            .retain(|origin| optional_origins.iter().any(|offered| offered == origin));
        entry.manifest_version = manifest.manifest_version;
        entry.compatible = compatible;
        entry.warnings = warnings;
        entry.icon = icon_path(manifest);
        entry.upstream_id = upstream_id;
        entry.update = None;
        entry.clone()
    };
    registry
        .save(profile)
        .map_err(|error| format!("cannot save the extension list: {error}"))?;
    Ok(updated)
}

/// The icon the manager shows: the largest size the manifest lists.
fn icon_path(manifest: &Manifest) -> Option<String> {
    manifest
        .icons
        .iter()
        .filter_map(|(size, path)| size.parse::<u32>().ok().map(|size| (size, path)))
        .max_by_key(|(size, _)| *size)
        .map(|(_, path)| path.clone())
        .or_else(|| manifest.icons.values().next().cloned())
}

/// The first four bytes of a file, for the package sniffer.
fn read_head(path: &Path) -> Result<[u8; 4], String> {
    use std::io::Read;
    let mut head = [0u8; 4];
    let mut file = fs::File::open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let read = file.read(&mut head).unwrap_or(0);
    if read < 4 {
        return Err(format!("{} is too small to be a package", path.display()));
    }
    Ok(head)
}

/// Reads a package file, with the size cap.
fn read_package(path: &Path) -> Result<Vec<u8>, String> {
    check_size(path)?;
    fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn check_size(path: &Path) -> Result<(), String> {
    let length = fs::metadata(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?
        .len();
    if length > MAX_PACKAGE_BYTES {
        return Err(format!(
            "the package is larger than {} MB",
            MAX_PACKAGE_BYTES / (1024 * 1024)
        ));
    }
    Ok(())
}

/// A fresh staging directory inside the profile's extensions folder.
fn staging_dir(profile: &Profile) -> Result<PathBuf, String> {
    let base = extensions_root(profile);
    fs::create_dir_all(&base).map_err(|error| format!("cannot use {}: {error}", base.display()))?;
    let staging = base.join(format!(".staging-{}", registry::new_id()));
    fs::create_dir_all(&staging)
        .map_err(|error| format!("cannot create {}: {error}", staging.display()))?;
    Ok(staging)
}

/// 32 hex characters that come from `key`, so the same Firefox add-on keeps the
/// same Foxium id through every update and reinstall.
pub fn stable_id(namespace: &str, key: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, format!("{namespace}:{key}").as_bytes());
    let mut id = String::with_capacity(32);
    for byte in &digest.as_ref()[..16] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

/// How much one extension may copy.
#[derive(Default)]
struct Budget {
    files: usize,
    bytes: u64,
}

/// Copies a directory tree, refusing links and anything past the budget.
fn copy_tree(source: &Path, target: &Path, budget: &mut Budget) -> Result<(), String> {
    fs::create_dir_all(target).map_err(|error| format!("cannot create {}: {error}", target.display()))?;
    let mut entries: Vec<_> = fs::read_dir(source)
        .map_err(|error| format!("cannot read {}: {error}", source.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("cannot read {}: {error}", source.display()))?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let from = entry.path();
        let to = target.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|error| format!("cannot read {}: {error}", from.display()))?;

        // A symbolic link could point anywhere; it is not part of the copy.
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            copy_tree(&from, &to, budget)?;
        } else if kind.is_file() {
            budget.files += 1;
            if budget.files > MAX_FILES {
                return Err(format!("the extension holds more than {MAX_FILES} files"));
            }
            let length = entry
                .metadata()
                .map_err(|error| format!("cannot read {}: {error}", from.display()))?
                .len();
            budget.bytes = budget.bytes.saturating_add(length);
            if budget.bytes > MAX_BYTES {
                return Err(format!(
                    "the extension is larger than {} MB",
                    MAX_BYTES / (1024 * 1024)
                ));
            }
            fs::copy(&from, &to)
                .map_err(|error| format!("cannot copy {}: {error}", from.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::testing::scratch;
    use std::io::Write;

    const MANIFEST: &str = r#"{
        "manifest_version": 3,
        "name": "Page Modifier",
        "version": "1.0.0",
        "description": "Changes the page background.",
        "permissions": ["storage"],
        "host_permissions": ["http://127.0.0.1:8790/*"],
        "content_scripts": [{
            "matches": ["http://127.0.0.1:8790/*"],
            "js": ["content.js"],
            "css": ["style.css"],
            "run_at": "document_end"
        }]
    }"#;
    const SCRIPT: &str = "document.body.style.backgroundColor = '#123f2a';";
    const STYLE: &str = "#foxium-page-modifier { position: fixed; }";

    fn write_extension(directory: &Path, manifest: &str) {
        fs::create_dir_all(directory.join("js")).expect("directory");
        fs::write(directory.join("manifest.json"), manifest).expect("manifest");
        fs::write(directory.join("js/content.js"), SCRIPT).expect("script");
        fs::write(directory.join("style.css"), STYLE).expect("style");
    }

    fn profile(name: &str) -> (PathBuf, Profile) {
        let root = scratch(name);
        let profile = Profile::open(&root).expect("profile");
        (root, profile)
    }

    #[test]
    fn a_directory_install_copies_the_files_and_records_the_manifest() {
        let (root, profile) = profile("install-directory");
        let source = root.join("source");
        write_extension(&source, MANIFEST);

        let mut registry = Registry::default();
        let entry = install_from_directory(&mut registry, &profile, &source, true).expect("install");

        assert_eq!(entry.name, "Page Modifier");
        assert_eq!(entry.version, "1.0.0");
        assert_eq!(entry.source, InstallSource::Directory);
        assert!(entry.enabled);
        assert!(entry.compatible);
        assert!(entry.developer_mode);
        assert_eq!(entry.permissions, vec!["storage".to_string()]);
        assert_eq!(entry.manifest_version, 3);
        assert_eq!(entry.id.len(), 32);

        let installed = PathBuf::from(&entry.directory);
        assert!(installed.is_dir(), "the copy exists");
        assert_eq!(fs::read_to_string(installed.join("js/content.js")).expect("script"), SCRIPT);
        assert!(entry.directory.starts_with(profile.root().to_string_lossy().as_ref()));

        // The registry really holds it, and so does the saved document.
        assert_eq!(registry.len(), 1);
        let loaded = Registry::load(&profile);
        assert_eq!(loaded.value.len(), 1);
        assert_eq!(loaded.value.all()[0].directory, entry.directory);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn developer_mode_off_refuses_a_local_extension() {
        let (root, profile) = profile("install-no-developer");
        let source = root.join("source");
        write_extension(&source, MANIFEST);

        let mut registry = Registry::default();
        let error = install_from_directory(&mut registry, &profile, &source, false)
            .expect_err("unsigned extensions need developer mode");
        assert!(error.contains("Developer Mode"), "{error}");
        assert!(registry.is_empty());
        assert!(
            fs::read_dir(extensions_root(&profile))
                .expect("directory")
                .next()
                .is_none(),
            "nothing was copied"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn installing_the_same_extension_twice_is_refused_and_changes_nothing() {
        let (root, profile) = profile("install-twice");
        let source = root.join("source");
        write_extension(&source, MANIFEST);

        let mut registry = Registry::default();
        let first = install_from_directory(&mut registry, &profile, &source, true).expect("install");
        let error = install_from_directory(&mut registry, &profile, &source, true)
            .expect_err("the second install is refused");
        assert!(error.contains("already installed"), "{error}");
        assert_eq!(registry.len(), 1);

        let copies: Vec<String> = fs::read_dir(extensions_root(&profile))
            .expect("directory")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(copies, vec![first.id.clone()], "only the first copy exists");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlink_in_the_source_is_not_copied() {
        let (root, profile) = profile("install-symlink");
        let source = root.join("source");
        write_extension(&source, MANIFEST);
        let outside = root.join("outside.txt");
        fs::write(&outside, "secret").expect("outside file");
        std::os::unix::fs::symlink(&outside, source.join("link.txt")).expect("symlink");

        let mut registry = Registry::default();
        let entry = install_from_directory(&mut registry, &profile, &source, true).expect("install");
        assert!(
            !PathBuf::from(&entry.directory).join("link.txt").exists(),
            "a link is not part of the copy"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Builds a ZIP archive with stored entries, as `zip::tests` does.
    fn build_zip(path: &Path, files: &[(&str, &[u8])]) {
        fn push_u16(out: &mut Vec<u8>, value: u16) {
            out.extend_from_slice(&value.to_le_bytes());
        }
        fn push_u32(out: &mut Vec<u8>, value: u32) {
            out.extend_from_slice(&value.to_le_bytes());
        }

        let mut out = Vec::new();
        let mut directory = Vec::new();
        let mut offsets = Vec::new();
        for (name, data) in files {
            offsets.push(out.len() as u32);
            push_u32(&mut out, 0x0403_4b50);
            push_u16(&mut out, 20);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            push_u32(&mut out, 0);
            push_u32(&mut out, data.len() as u32);
            push_u32(&mut out, data.len() as u32);
            push_u16(&mut out, name.len() as u16);
            push_u16(&mut out, 0);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
        }
        for ((name, data), offset) in files.iter().zip(&offsets) {
            push_u32(&mut directory, 0x0201_4b50);
            push_u16(&mut directory, 20);
            push_u16(&mut directory, 20);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u32(&mut directory, 0);
            push_u32(&mut directory, data.len() as u32);
            push_u32(&mut directory, data.len() as u32);
            push_u16(&mut directory, name.len() as u16);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u16(&mut directory, 0);
            push_u32(&mut directory, 0);
            push_u32(&mut directory, *offset);
            directory.extend_from_slice(name.as_bytes());
        }
        let directory_offset = out.len() as u32;
        out.extend_from_slice(&directory);
        push_u32(&mut out, 0x0605_4b50);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, files.len() as u16);
        push_u16(&mut out, files.len() as u16);
        push_u32(&mut out, directory.len() as u32);
        push_u32(&mut out, directory_offset);
        push_u16(&mut out, 0);

        let mut file = fs::File::create(path).expect("archive");
        file.write_all(&out).expect("archive bytes");
    }

    #[test]
    fn a_zip_install_works_when_the_manifest_is_at_the_root() {
        let (root, profile) = profile("install-zip-root");
        let archive = root.join("page-modifier.zip");
        build_zip(
            &archive,
            &[
                ("manifest.json", MANIFEST.as_bytes()),
                ("js/content.js", SCRIPT.as_bytes()),
                ("style.css", STYLE.as_bytes()),
            ],
        );

        let mut registry = Registry::default();
        let entry = install_from_zip(&mut registry, &profile, &archive, true).expect("install");
        assert_eq!(entry.source, InstallSource::Zip);
        assert_eq!(entry.name, "Page Modifier");
        assert_eq!(
            fs::read_to_string(PathBuf::from(&entry.directory).join("style.css")).expect("style"),
            STYLE
        );
        assert!(
            !extensions_root(&profile)
                .read_dir()
                .expect("list")
                .any(|entry| entry.expect("entry").file_name().to_string_lossy().starts_with(".staging-")),
            "the staging directory is gone"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_zip_install_finds_the_manifest_in_one_folder() {
        let (root, profile) = profile("install-zip-folder");
        let archive = root.join("wrapped.zip");
        build_zip(
            &archive,
            &[
                ("page-modifier/manifest.json", MANIFEST.as_bytes()),
                ("page-modifier/content.js", SCRIPT.as_bytes()),
            ],
        );

        let mut registry = Registry::default();
        let entry = install_from_zip(&mut registry, &profile, &archive, true).expect("install");
        assert!(
            PathBuf::from(&entry.directory).join("manifest.json").is_file(),
            "the folder contents are the extension, not the folder"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_zip_without_a_manifest_is_refused_and_leaves_no_staging() {
        let (root, profile) = profile("install-zip-bad");
        let archive = root.join("broken.zip");
        build_zip(&archive, &[("readme.txt", b"nothing here")]);

        let mut registry = Registry::default();
        let error = install_from_zip(&mut registry, &profile, &archive, true)
            .expect_err("no manifest");
        assert!(error.contains("manifest.json"), "{error}");
        assert!(registry.is_empty());
        assert!(
            !extensions_root(&profile)
                .read_dir()
                .expect("list")
                .any(|entry| entry.expect("entry").file_name().to_string_lossy().starts_with(".staging-")),
            "the staging directory was removed"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_that_is_not_a_zip_is_refused() {
        let (root, profile) = profile("install-not-zip");
        let archive = root.join("notes.txt");
        fs::write(&archive, b"not an archive").expect("file");
        let mut registry = Registry::default();
        let error = install_from_zip(&mut registry, &profile, &archive, true)
            .expect_err("the name is not a .zip");
        assert!(error.contains(".zip"), "{error}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_deletes_the_files_the_storage_and_the_entry() {
        let (root, profile) = profile("install-remove");
        let source = root.join("source");
        write_extension(&source, MANIFEST);
        let mut registry = Registry::default();
        let entry = install_from_directory(&mut registry, &profile, &source, true).expect("install");

        let storage = storage_dir(&profile);
        fs::create_dir_all(&storage).expect("storage directory");
        fs::write(storage.join(format!("{}.json", entry.id)), br#"{"count":3}"#).expect("storage");

        remove(&mut registry, &profile, &entry.id).expect("remove");
        assert!(registry.is_empty());
        assert!(!PathBuf::from(&entry.directory).exists(), "the files are gone");
        assert!(
            !storage.join(format!("{}.json", entry.id)).exists(),
            "the stored data is gone"
        );
        assert!(Registry::load(&profile).value.is_empty(), "the saved list is empty");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn removing_an_unknown_extension_is_an_error_not_a_silent_no_op() {
        let (root, profile) = profile("install-remove-unknown");
        let mut registry = Registry::default();
        let error = remove(&mut registry, &profile, "0123456789abcdef0123456789abcdef")
            .expect_err("nothing to remove");
        assert!(error.contains("is installed") || error.contains("no extension"), "{error}");
        let _ = fs::remove_dir_all(&root);
    }
}
