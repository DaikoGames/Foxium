//! Update checks for the two stores, as pure functions.
//!
//! Nothing here touches the registry, the profile or GTK: an update check is one
//! HTTPS request to an official endpoint, and the bytes it downloads are checked
//! again by [`super::install`] before they can replace anything. That split lets
//! the manager run a check on a worker thread and apply the answer on the GTK
//! thread, so a slow store never freezes the window.
//!
//! How an update is found:
//!
//! - **Chrome Web Store:** the same update service Chrome uses, asked about one
//!   extension (`response=updatecheck`). The answer names the newest version and
//!   the CRX3 address. A `noupdate` status is a complete answer, not an error.
//! - **Firefox Add-ons:** the public add-on API (`/api/v5/addons/addon/<slug>/`)
//!   names the newest version and the signed XPI address.
//!
//! The check never installs. It returns a [`Release`]; the caller shows it to the
//! user, and only a user action downloads it.

use super::store::{self, Store};
use super::version;

/// The most bytes one update check answer may take.
const MAX_ANSWER: usize = 512 * 1024;

/// One installed extension, as a check needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub store: Store,
    /// The Chrome id or the Firefox add-on slug.
    pub key: String,
    /// The version that is installed now.
    pub version: String,
}

/// A newer package the store offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub url: String,
}

/// Asks the store for the newest version. `Ok(None)` means "no update".
///
/// Errors are plain sentences for the manager: a store that cannot be reached
/// must not look like "up to date".
pub fn check(request: &Request) -> Result<Option<Release>, String> {
    let release = match request.store {
        Store::ChromeWebStore => {
            if !store::is_cws_id(&request.key) {
                return Err("the Chrome id of this extension is not valid".into());
            }
            let xml = store::fetch_text(
                &store::update_check_url(&request.key, &request.version),
                MAX_ANSWER,
            )?;
            let answer = store::parse_update_check(&xml);
            match answer.status.as_str() {
                "ok" | "update_available" => {}
                "noupdate" => return Ok(None),
                other => {
                    return Err(format!(
                        "the Chrome update service answered {other:?} instead of a version"
                    ));
                }
            }
            let Some(found) = answer.version else {
                return Err("the Chrome update service did not name a version".into());
            };
            if !version::is_newer(&found, &request.version) {
                return Ok(None);
            }
            Release {
                version: found,
                url: answer
                    .download_url
                    .unwrap_or_else(|| store::crx_url(&request.key)),
            }
        }
        Store::FirefoxAddons => {
            if !store::is_amo_slug(&request.key) {
                return Err("the Firefox add-on name of this extension is not valid".into());
            }
            let json = store::fetch_text(&store::amo_api_url(&request.key), MAX_ANSWER)?;
            let info = store::parse_amo_info(&json);
            let Some(found) = info.version else {
                return Err("the add-on service did not name a version".into());
            };
            if !version::is_newer(&found, &request.version) {
                return Ok(None);
            }
            let url = info
                .file_url
                .unwrap_or_else(|| store::xpi_url(&request.key));
            Release {
                version: found,
                url,
            }
        }
    };
    Ok(Some(release))
}

/// Downloads the package of a release. The bytes are not trusted yet: the
/// installer verifies them before it replaces anything.
pub fn download(release: &Release) -> Result<Vec<u8>, String> {
    let bytes = store::fetch(&release.url, super::install::MAX_PACKAGE_BYTES as usize)?;
    if bytes.is_empty() {
        return Err(format!(
            "the store returned an empty package for {} (the extension may ask for a newer \
             browser than Foxium claims)",
            release.version
        ));
    }
    Ok(bytes)
}

/// Writes downloaded bytes to a temporary file, because the package readers
/// take a path. The caller removes the file.
pub fn temporary_package(bytes: &[u8], name: &str) -> Result<std::path::PathBuf, String> {
    let unique = format!(
        "foxium-package-{}-{}.pkg",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    );
    let path = std::env::temp_dir().join(unique);
    std::fs::write(&path, bytes).map_err(|error| format!("cannot write {name}: {error}"))?;
    Ok(path)
}
