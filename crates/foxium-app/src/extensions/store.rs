//! The two official extension stores, and the files they distribute.
//!
//! Foxium can show the real store pages, but the store pages themselves cannot
//! install anything into a browser that is not Chrome or Firefox: the Chrome
//! Web Store button talks to a private Chrome API, and the Firefox Add-ons
//! button uses `InstallTrigger`. Foxium therefore installs through the public
//! download addresses that the two vendors publish for their own browsers:
//!
//! - Chrome: `https://clients2.google.com/service/update2/crx`, the update
//!   service every Chrome installation uses. `response=redirect` answers with
//!   the CRX3 package itself. It needs a product version number, so this file
//!   sends [`PRODUCT_VERSION`]; that is the only place where Foxium names a
//!   Chrome version, and it is not a claim to be Chrome.
//! - Firefox: `https://addons.mozilla.org/firefox/downloads/latest/<slug>/
//!   latest.xpi`, the stable official redirect for the newest signed package.
//!
//! Nothing here trusts a mirror. [`fetch`] refuses any address that is not
//! `https` on one of the official hosts in [`is_official_host`], and it checks
//! the address again after the redirects, because a redirect is the one place
//! where a download can leave the store. The package redirect goes to
//! `clients2.googleusercontent.com`, which is Google's own CRX host, so that
//! host is allowed as well. The signature of the package is checked separately
//! (`crx`, `xpi`); this module only moves bytes.
//!
//! One answer needs care: the Chrome service replies **204 No Content** when it
//! has no package for the product version in the request. A package can be
//! absent because it left the store, but also because it asks for a newer
//! browser than the one the request claims. [`fetch`] returns that answer as an
//! empty body, and the installer says so in words instead of installing
//! nothing and reporting success.

use std::time::Duration;

use url::Url;
use ureq::ResponseExt;

/// The product version the Chrome update service expects. The service has no
/// way to ask a non-Chrome browser, and it refuses a request without one: it
/// answers 204 when the extension asks for a newer WebExtension level than the
/// number claims. `140.0.0.0` is the level this build implements (Manifest V3);
/// it is a capability number for the request, not a claim to be Chrome.
pub const PRODUCT_VERSION: &str = "140.0.0.0";
/// What Foxium calls itself. Never a Chrome or Firefox user agent: the stores
/// must be able to tell that this is not their own browser.
pub const USER_AGENT: &str = "Foxium/0.1 (extension installer)";
/// How long one store request may take.
const TIMEOUT: Duration = Duration::from_secs(120);
/// How many redirects one request may follow.
const MAX_REDIRECTS: u32 = 10;

/// One of the two stores Foxium supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Store {
    ChromeWebStore,
    FirefoxAddons,
}

impl Store {
    /// The name a user knows.
    pub fn label(self) -> &'static str {
        match self {
            Self::ChromeWebStore => "Chrome Web Store",
            Self::FirefoxAddons => "Firefox Add-ons",
        }
    }

    /// One line for the Extension Manager.
    pub fn description(self) -> &'static str {
        match self {
            Self::ChromeWebStore => "Google's store; packages come from Google's official update service.",
            Self::FirefoxAddons => "Mozilla's store; packages are the signed XPIs that Mozilla publishes.",
        }
    }
}

/// What a store address points at: the store and the key that names the
/// extension inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub store: Store,
    /// The 32 character Chrome extension id, or the Firefox add-on slug.
    pub key: String,
}

/// Reads a store address. `None` for every other address.
///
/// Accepted forms:
///
/// - `https://chromewebstore.google.com/detail/<slug>/<32 a-p id>`,
/// - `https://chrome.google.com/webstore/detail/<slug>/<32 a-p id>`,
/// - `https://addons.mozilla.org/<locale>/firefox/addon/<slug>/`, and the
///   shorter `/firefox/addon/<slug>/`, `/android/addon/<slug>/` and
///   `/addon/<slug>/` forms.
///
/// Only `https` is accepted, and only on those hosts.
pub fn parse_url(url: &str) -> Option<Target> {
    let parsed = Url::parse(url.trim()).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    match host.as_str() {
        "chromewebstore.google.com" => {
            if segments.first().copied()? != "detail" {
                return None;
            }
            let id = segments.last().copied()?;
            if !is_cws_id(id) {
                return None;
            }
            Some(Target {
                store: Store::ChromeWebStore,
                key: id.to_ascii_lowercase(),
            })
        }
        "chrome.google.com" => {
            if segments.len() < 3 || segments[0] != "webstore" || segments[1] != "detail" {
                return None;
            }
            let id = segments.last().copied()?;
            if !is_cws_id(id) {
                return None;
            }
            Some(Target {
                store: Store::ChromeWebStore,
                key: id.to_ascii_lowercase(),
            })
        }
        "addons.mozilla.org" => {
            let index = segments.iter().position(|segment| *segment == "addon")?;
            let slug = segments.get(index + 1).copied()?;
            if !is_amo_slug(slug) {
                return None;
            }
            Some(Target {
                store: Store::FirefoxAddons,
                key: slug.to_string(),
            })
        }
        _ => None,
    }
}

/// True for a Chrome extension id: exactly 32 characters in `a` to `p`.
pub fn is_cws_id(id: &str) -> bool {
    id.len() == 32
        && id
            .chars()
            .all(|character| character.is_ascii_lowercase() && character <= 'p')
}

/// True for a Mozilla add-on slug.
pub fn is_amo_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 100
        && !slug.starts_with('-')
        && slug
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-' || character == '_')
}

/// The official download address of one Chrome Web Store package.
pub fn crx_url(id: &str) -> String {
    format!(
        "https://clients2.google.com/service/update2/crx?response=redirect&prodversion={PRODUCT_VERSION}&acceptformat=crx3&x=id%3D{id}%26uc"
    )
}

/// The official download address of the newest signed Firefox package.
pub fn xpi_url(slug: &str) -> String {
    format!("https://addons.mozilla.org/firefox/downloads/latest/{slug}/latest.xpi")
}

/// The official update check of one Chrome Web Store package.
pub fn update_check_url(id: &str, current_version: &str) -> String {
    let version: String = current_version
        .chars()
        .filter(|character| character.is_ascii_digit() || *character == '.')
        .collect();
    let version = if version.is_empty() || version == "." {
        "0".to_string()
    } else {
        version
    };
    format!(
        "https://clients2.google.com/service/update2/crx?response=updatecheck&prodversion={PRODUCT_VERSION}&acceptformat=crx3&x=id%3D{id}%26v%3D{version}%26uc"
    )
}

/// The official AMO API record of one add-on.
///
/// `https://addons.mozilla.org/api/v5/addons/addon/<slug>/` is the public read
/// API that Mozilla documents for clients; it answers JSON with the current
/// version and the address of its signed package.
pub fn amo_api_url(slug: &str) -> String {
    format!("https://addons.mozilla.org/api/v5/addons/addon/{slug}/")
}

/// The two values Foxium needs from the AMO record of an add-on.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AmoInfo {
    /// `current_version.version`, such as `1.60.0`.
    pub version: Option<String>,
    /// `current_version.file.url`: the signed XPI, on `addons.mozilla.org`.
    pub file_url: Option<String>,
}

/// Reads the AMO record of an add-on. A record that cannot be read is empty,
/// and the caller reports "no answer from the store" instead of guessing.
pub fn parse_amo_info(json: &str) -> AmoInfo {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return AmoInfo::default();
    };
    let current = value.get("current_version");
    let version = current
        .and_then(|current| current.get("version"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let file_url = current
        .and_then(|current| current.get("file"))
        .and_then(|file| file.get("url"))
        .and_then(serde_json::Value::as_str)
        .filter(|url| is_xpi_address(url))
        .map(str::to_string);
    AmoInfo { version, file_url }
}

/// True for an `https` package address on `addons.mozilla.org`.
fn is_xpi_address(url: &str) -> bool {
    match Url::parse(url) {
        Ok(parsed) => {
            parsed.scheme() == "https"
                && parsed
                    .host_str()
                    .is_some_and(|host| host.eq_ignore_ascii_case("addons.mozilla.org"))
        }
        Err(_) => false,
    }
}

/// What an update check answered.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateCheck {
    /// `ok`, `noupdate`, `unknown` and the other statuses of the service.
    pub status: String,
    /// The version the service offers, when it offers one.
    pub version: Option<String>,
    /// The package address, when the service offers one.
    pub download_url: Option<String>,
}

/// Reads the answer of a Chrome update check.
///
/// The document looks like this, and only these three values are used:
///
/// ```text
/// <gupdate xmlns="http://www.google.com/update2/response" ...>
///   <app appid="...">
///     <updatecheck status="ok" version="1.4.2"/>
///     <urls><url codebase="https://clients2.google.com/service/update2/crx?..."/></urls>
///   </app>
/// </gupdate>
/// ```
pub fn parse_update_check(xml: &str) -> UpdateCheck {
    let mut check = UpdateCheck::default();
    match tag_attributes(xml, "updatecheck") {
        Some(tag) => {
            check.status = attribute(tag, "status").unwrap_or_else(|| "unknown".to_string());
            check.version = attribute(tag, "version");
        }
        None => check.status = "unknown".to_string(),
    }
    if let Some(tag) = tag_attributes(xml, "url") {
        check.download_url = attribute(tag, "codebase");
    }
    check
}

/// The text of the first `<name ...>` start tag, attributes only.
fn tag_attributes<'a>(document: &'a str, name: &str) -> Option<&'a str> {
    let opener = format!("<{name}");
    let mut offset = 0;
    while let Some(index) = document[offset..].find(&opener) {
        let start = offset + index + opener.len();
        let next = document[start..].chars().next();
        let is_tag = matches!(next, Some(character) if character.is_whitespace() || character == '>' || character == '/');
        if is_tag {
            let end = document[start..].find('>').map(|end| start + end)?;
            return Some(&document[start..end]);
        }
        offset = start;
    }
    None
}

/// One `name="value"` attribute of a start tag.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(rest[..end].replace("&amp;", "&"))
}

/// Downloads one file, but only from an official store host.
///
/// `limit` is the largest file Foxium accepts. The address and the address
/// after the redirects must both pass [`is_official_host`].
pub fn fetch(url: &str, limit: usize) -> Result<Vec<u8>, String> {
    check_url(url)?;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent(USER_AGENT)
        .max_redirects(MAX_REDIRECTS)
        .build()
        .into();
    let mut response = agent.get(url).call().map_err(describe)?;

    let status = response.status().as_u16();
    // 204 is the update service's "no package for this id": the extension is
    // not in the store any more, or the store does not offer it to this
    // product. Chrome shows the same thing as "not available".
    if status == 204 {
        return Err(
            "the store has no package for this extension; it may have been removed from the \
             store"
                .to_string(),
        );
    }
    if !(200..300).contains(&status) {
        return Err(format!("the store answered HTTP {status}"));
    }
    // A store redirect must not carry the download to a third party.
    let final_url = response.get_uri().to_string();
    check_url(&final_url)?;

    if let Some(length) = response.body().content_length()
        && length > limit as u64
    {
        return Err(too_large(limit));
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(limit as u64)
        .read_to_vec()
        .map_err(describe)?;
    if bytes.is_empty() {
        return Err(
            "the store sent an empty answer; the extension may have been removed from the store"
                .to_string(),
        );
    }
    Ok(bytes)
}

/// [`fetch`] for a text document, such as an add-on page or an update check.
pub fn fetch_text(url: &str, limit: usize) -> Result<String, String> {
    let bytes = fetch(url, limit)?;
    String::from_utf8(bytes).map_err(|_| "the store sent text that is not UTF-8".to_string())
}

/// True for the hosts Foxium is allowed to download extension packages from.
///
/// `clients2.googleusercontent.com` is Google's CRX host, the place the update
/// service redirects a package download to. `redirector.gvt1.com` is Google's
/// download redirector, which some packages use instead.
pub fn is_official_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "chromewebstore.google.com"
            | "chrome.google.com"
            | "clients2.google.com"
            | "clients2.googleusercontent.com"
            | "redirector.gvt1.com"
            | "addons.mozilla.org"
            | "services.addons.mozilla.org"
    )
}

/// Finds the `.xpi` download link in an add-on page.
///
/// Mozilla puts the newest signed package behind a link such as
/// `/en-US/firefox/downloads/file/4321/ublock_origin-1.60.0.xpi`. The link is
/// returned as an absolute address, and only when it is on
/// `addons.mozilla.org`.
pub fn find_xpi_link(html: &str, page_url: &str) -> Option<String> {
    let base = Url::parse(page_url).ok()?;
    let mut offset = 0;
    while let Some(index) = html[offset..].find(".xpi") {
        let end = offset + index + 4;
        offset = end;
        let start = html[..end]
            .rfind(|character: char| {
                character == '"' || character == '\'' || character == '(' || character == '<' || character.is_whitespace()
            })
            .map(|index| index + 1)
            .unwrap_or(0);
        let candidate = html[start..end].replace("&amp;", "&");
        if candidate.is_empty() {
            continue;
        }
        let absolute = if candidate.starts_with("https://") || candidate.starts_with("http://") {
            candidate
        } else if candidate.starts_with('/') {
            match base.host_str() {
                Some(host) => format!("https://{host}{candidate}"),
                None => continue,
            }
        } else {
            match base.join(&candidate) {
                Ok(joined) => joined.to_string(),
                Err(_) => continue,
            }
        };
        let Ok(parsed) = Url::parse(&absolute) else {
            continue;
        };
        if parsed.scheme() == "https"
            && parsed.host_str().is_some_and(|host| host.eq_ignore_ascii_case("addons.mozilla.org"))
        {
            return Some(absolute);
        }
    }
    None
}

/// Refuses an address that is not `https` on an official store host.
fn check_url(url: &str) -> Result<(), String> {
    let parsed = Url::parse(url).map_err(|error| format!("that address cannot be fetched: {error}"))?;
    if parsed.scheme() != "https" {
        return Err("Foxium downloads extension packages over https only".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("an address with a user name is refused".to_string());
    }
    if parsed.port().is_some() {
        return Err("an address with a port is refused".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "that address has no host".to_string())?;
    if !is_official_host(host) {
        return Err(format!("{host} is not an official store host"));
    }
    Ok(())
}

fn too_large(limit: usize) -> String {
    format!("the file is larger than the {limit} byte limit")
}

/// Turns a ureq error into a sentence.
fn describe(error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(code) => format!("the store answered HTTP {code}"),
        ureq::Error::HostNotFound => "the store host was not found".to_string(),
        ureq::Error::BadUri(reason) => format!("that address cannot be fetched: {reason}"),
        ureq::Error::Io(error) => format!("the connection failed: {error}"),
        ureq::Error::Timeout(_) => "the store did not answer in time".to_string(),
        ureq::Error::Tls(reason) => format!("the secure connection failed: {reason}"),
        ureq::Error::ConnectionFailed => "the connection failed".to_string(),
        ureq::Error::TooManyRedirects => "the store redirected too many times".to_string(),
        ureq::Error::BodyExceedsLimit(limit) => too_large(limit as usize),
        other => format!("the download failed: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UBLOCK: &str = "cjpalhdlnbpafiamejdnhcphjbkeiagm";

    #[test]
    fn a_chrome_web_store_detail_page_names_its_extension() {
        let url = format!("https://chromewebstore.google.com/detail/ublock-origin/{UBLOCK}?hl=en");
        let target = parse_url(&url).expect("the store address is understood");
        assert_eq!(target.store, Store::ChromeWebStore);
        assert_eq!(target.key, UBLOCK);

        let short = format!("https://chromewebstore.google.com/detail/{UBLOCK}");
        assert_eq!(parse_url(&short).expect("the short form works").key, UBLOCK);

        let old = format!("https://chrome.google.com/webstore/detail/ublock-origin/{UBLOCK}");
        assert_eq!(parse_url(&old).expect("the old form works").key, UBLOCK);
    }

    #[test]
    fn a_firefox_addons_page_names_its_addon() {
        for url in [
            "https://addons.mozilla.org/en-US/firefox/addon/ublock-origin/",
            "https://addons.mozilla.org/firefox/addon/ublock-origin/",
            "https://addons.mozilla.org/de/android/addon/ublock-origin/",
            "https://addons.mozilla.org/addon/ublock-origin",
            "https://addons.mozilla.org/en-US/firefox/addon/ublock-origin/reviews/",
        ] {
            let target = parse_url(url).expect("the add-on address is understood");
            assert_eq!(target.store, Store::FirefoxAddons, "{url}");
            assert_eq!(target.key, "ublock-origin", "{url}");
        }
    }

    #[test]
    fn other_addresses_are_refused() {
        let with_id = format!("https://example.com/detail/x/{UBLOCK}");
        let with_letter = "https://chromewebstore.google.com/detail/x/cjpalhdlnbpafiamejdnhcphjbkeiaqm";
        let http = format!("http://chromewebstore.google.com/detail/x/{UBLOCK}");
        for url in [
            with_id.as_str(),
            with_letter,
            http.as_str(),
            "https://chromewebstore.google.com/",
            "https://chromewebstore.google.com/detail/x",
            "https://addons.mozilla.org/en-US/firefox/",
            "https://addons.mozilla.org/en-US/firefox/addon/",
            "https://addons.mozilla.org/en-US/firefox/addon/bad%20slug/",
            "https://addons.mozilla.org/en-US/firefox/search/?q=dark",
            "https://evil.example/firefox/addon/ublock-origin/",
            "not an address",
            "",
        ] {
            assert!(parse_url(url).is_none(), "{url} must be refused");
        }
    }

    #[test]
    fn the_download_addresses_are_the_official_ones() {
        assert_eq!(
            crx_url(UBLOCK),
            "https://clients2.google.com/service/update2/crx?response=redirect&prodversion=140.0.0.0&acceptformat=crx3&x=id%3Dcjpalhdlnbpafiamejdnhcphjbkeiagm%26uc"
        );
        assert_eq!(
            xpi_url("ublock-origin"),
            "https://addons.mozilla.org/firefox/downloads/latest/ublock-origin/latest.xpi"
        );
        assert_eq!(
            update_check_url(UBLOCK, "1.2.3"),
            "https://clients2.google.com/service/update2/crx?response=updatecheck&prodversion=140.0.0.0&acceptformat=crx3&x=id%3Dcjpalhdlnbpafiamejdnhcphjbkeiagm%26v%3D1.2.3%26uc"
        );
        // A version with anything odd in it is reduced to digits and dots.
        assert_eq!(
            update_check_url(UBLOCK, "1.2&x=y"),
            "https://clients2.google.com/service/update2/crx?response=updatecheck&prodversion=140.0.0.0&acceptformat=crx3&x=id%3Dcjpalhdlnbpafiamejdnhcphjbkeiagm%26v%3D1.2%26uc"
        );
        assert_eq!(
            update_check_url(UBLOCK, "bad"),
            "https://clients2.google.com/service/update2/crx?response=updatecheck&prodversion=140.0.0.0&acceptformat=crx3&x=id%3Dcjpalhdlnbpafiamejdnhcphjbkeiagm%26v%3D0%26uc"
        );
    }

    #[test]
    fn an_update_check_is_read() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
            <gupdate xmlns="http://www.google.com/update2/response" protocol="2.0" server="prod">
              <daystart elapsed_seconds="41000"/>
              <app appid="cjpalhdlnbpafiamejdnhcphjbkeiagm" status="ok">
                <updatecheck status="ok" version="1.60.0">
                  <urls>
                    <url codebase="https://clients2.google.com/service/update2/crx?response=redirect&amp;x=id%3Dabc%26uc"/>
                  </urls>
                </updatecheck>
              </app>
            </gupdate>"#;
        let check = parse_update_check(xml);
        assert_eq!(check.status, "ok");
        assert_eq!(check.version.as_deref(), Some("1.60.0"));
        assert_eq!(
            check.download_url.as_deref(),
            Some("https://clients2.google.com/service/update2/crx?response=redirect&x=id%3Dabc%26uc")
        );
    }

    #[test]
    fn an_update_check_without_an_update_says_so() {
        let xml = r#"<gupdate xmlns="http://www.google.com/update2/response">
              <app appid="x"><updatecheck status="noupdate"/></app>
            </gupdate>"#;
        let check = parse_update_check(xml);
        assert_eq!(check.status, "noupdate");
        assert_eq!(check.version, None);
        assert_eq!(check.download_url, None);
    }

    #[test]
    fn a_broken_update_check_is_unknown_not_a_panic() {
        for xml in ["", "<gupdate>", "<gupdate><updatecheck", "<urls>", "not xml at all"] {
            let check = parse_update_check(xml);
            assert_eq!(check.status, "unknown", "{xml}");
            assert_eq!(check.version, None);
        }
    }

    #[test]
    fn the_xpi_link_of_a_page_is_found() {
        let html = r#"<html><body>
            <a class="button" href="/en-US/firefox/downloads/file/4321/ublock_origin-1.60.0.xpi">Add to Firefox</a>
            <a href="https://addons.mozilla.org/firefox/downloads/file/4322/other-2.0.xpi">Other</a>
        </body></html>"#;
        let link = find_xpi_link(html, "https://addons.mozilla.org/en-US/firefox/addon/ublock-origin/")
            .expect("the first package link is found");
        assert_eq!(
            link,
            "https://addons.mozilla.org/en-US/firefox/downloads/file/4321/ublock_origin-1.60.0.xpi"
        );
    }

    #[test]
    fn a_page_without_a_package_link_has_none() {
        assert_eq!(
            find_xpi_link("<html><a href=\"/x/y.zip\">x</a></html>", "https://addons.mozilla.org/en-US/firefox/addon/x/"),
            None
        );
        // A link to another host is not a package Foxium will download.
        assert_eq!(
            find_xpi_link(
                "<a href=\"https://mirror.example/x.xpi\">x</a>",
                "https://addons.mozilla.org/en-US/firefox/addon/x/"
            ),
            None
        );
        assert_eq!(find_xpi_link("", "not an address"), None);
    }

    #[test]
    fn an_amo_record_gives_the_version_and_the_signed_package() {
        let json = r#"{
            "guid": "uBlock0@raymondhill.net",
            "slug": "ublock-origin",
            "name": {"en-US": "uBlock Origin"},
            "current_version": {
                "version": "1.60.0",
                "file": {
                    "url": "https://addons.mozilla.org/firefox/downloads/file/4321/ublock_origin-1.60.0.xpi",
                    "status": "public"
                }
            }
        }"#;
        let info = parse_amo_info(json);
        assert_eq!(info.version.as_deref(), Some("1.60.0"));
        assert_eq!(
            info.file_url.as_deref(),
            Some("https://addons.mozilla.org/firefox/downloads/file/4321/ublock_origin-1.60.0.xpi")
        );
        assert_eq!(
            amo_api_url("ublock-origin"),
            "https://addons.mozilla.org/api/v5/addons/addon/ublock-origin/"
        );
    }

    #[test]
    fn an_amo_record_without_a_package_or_with_a_foreign_one_is_ignored() {
        let no_file = r#"{"current_version": {"version": "2.0"}}"#;
        let info = parse_amo_info(no_file);
        assert_eq!(info.version.as_deref(), Some("2.0"));
        assert_eq!(info.file_url, None);

        let foreign = r#"{"current_version": {"version": "2.0",
            "file": {"url": "https://mirror.example/x.xpi"}}}"#;
        assert_eq!(parse_amo_info(foreign).file_url, None);

        assert_eq!(parse_amo_info("not json"), AmoInfo::default());
        assert_eq!(parse_amo_info(""), AmoInfo::default());
    }

    #[test]
    fn only_the_official_hosts_are_allowed() {
        for host in [
            "clients2.google.com",
            "chromewebstore.google.com",
            "clients2.googleusercontent.com",
            "redirector.gvt1.com",
            "addons.mozilla.org",
            "services.addons.mozilla.org",
        ] {
            assert!(is_official_host(host), "{host}");
        }
        for host in [
            "google.com",
            "clients2.google.com.evil.example",
            "addons.mozilla.org.example.com",
            "googleusercontent.com",
            "crx4chrome.com",
            "",
        ] {
            assert!(!is_official_host(host), "{host}");
        }
    }

    #[test]
    fn an_address_outside_the_stores_is_refused_before_any_request() {
        // A package redirect goes to Google's CRX host, so that one is allowed.
        assert!(
            check_url("https://clients2.googleusercontent.com/crx/blobs/A/B_1_0.crx").is_ok(),
            "the CRX host must be reachable"
        );
        for url in [
            "https://evil.example/package.crx",
            "http://clients2.google.com/service/update2/crx?x=1",
            "https://clients2.google.com:8443/service/update2/crx?x=1",
            "https://user:secret@clients2.google.com/service/update2/crx?x=1",
            "not an address",
        ] {
            assert!(check_url(url).is_err(), "{url} must be refused");
        }
    }

}
