//! Extension files that a page must load.
//!
//! A content script usually needs its own files: the page script it injects, a
//! style sheet, an image, a WebAssembly module. In Chrome,
//! `chrome.runtime.getURL("dist/ruffle.js")` returns a `chrome-extension:` URL
//! that the page can load. Servo 0.8 has no handler for such a scheme unless
//! the embedder registers one.
//!
//! The engine answers these requests itself. The app registers one extension
//! directory under a random token, and the page gets URLs on two addresses:
//!
//! ```text
//! http://127.0.0.1:47821/x/<token>/<path>   extension documents
//! chrome-extension://<token>/<path>         Chrome packages (runtime.getURL)
//! moz-extension://<token>/<path>            Firefox packages (runtime.getURL)
//! foxium-extension://<token>/<path>         Foxium's own alias (still served)
//! ```
//!
//! The loopback address is never bound: the web-resource hook answers it before
//! the network. `127.0.0.1` is a potentially trustworthy origin, so an `https`
//! page does not treat that answer as mixed content.
//!
//! A page script that an extension injects may inspect the address it is given.
//! Ruffle runs only when the scheme of its `publicPath` contains `extension`,
//! so content scripts get the private scheme instead. Servo needs a registered
//! handler for that scheme: without it, it replaces the answer with a mixed
//! content error (the scheme is not trustworthy, and the document is), and the
//! script fails to load. [`AssetProtocol`] is that handler; it is marked secure
//! and is the reason a page can load a script from this scheme at all.
//!
//! Only the files the manifest lists as web accessible are served, and only
//! under the token that was registered for them. A token is 32 hex characters
//! and dies with the document that received it.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use servo::protocol_handler::{
    DoneChannel, FetchContext, HttpStatus, NetworkError, ProtocolHandler, ProtocolRegistry, Request,
    ResourceFetchTiming, Response, ResponseBody,
};

/// The port in every asset URL. Nothing listens on it: the engine answers the
/// request before the network stack gets it.
pub const PORT: u16 = 47821;

/// Foxium's own extension scheme, kept as an alias for older pages.
pub const EXTENSION_SCHEME: &str = "foxium-extension";
/// The scheme Chrome extensions expect from `runtime.getURL`.
pub const CHROME_EXTENSION_SCHEME: &str = "chrome-extension";
/// The scheme Firefox add-ons expect from `runtime.getURL`.
pub const MOZ_EXTENSION_SCHEME: &str = "moz-extension";
/// Every scheme the asset table answers.
pub const EXTENSION_SCHEMES: [&str; 3] = [
    CHROME_EXTENSION_SCHEME,
    MOZ_EXTENSION_SCHEME,
    EXTENSION_SCHEME,
];

/// The largest file one request may return.
pub const MAX_ASSET_BYTES: u64 = 64 * 1024 * 1024;

/// The most files one grant may list.
pub const MAX_FILES: usize = 256;

/// The URL prefix a page loads its extension files from, ending in `/`.
///
/// The token is the one `Assets::register` was given. It is 32 hex characters
/// and dies with the document that received it.
pub fn base(token: &str) -> String {
    format!("http://127.0.0.1:{PORT}/x/{token}/")
}

/// The URL prefix a content script gets from `runtime.getURL`, ending in `/`.
///
/// G7.2.1: a page script that an extension injects inspects this address. Some
/// of them, Ruffle among them, refuse to run unless the scheme is the private
/// scheme of an extension. The engine answers this scheme in
/// [`Assets::serve`], before the network, exactly as it answers [`base`].
///
pub fn extension_base(token: &str) -> String {
    format!("{EXTENSION_SCHEME}://{token}/")
}

/// The scheme a package expects from `runtime.getURL`.
pub fn extension_scheme(firefox: bool) -> &'static str {
    if firefox {
        MOZ_EXTENSION_SCHEME
    } else {
        CHROME_EXTENSION_SCHEME
    }
}

/// The URL prefix a content script gets from `runtime.getURL`, ending in `/`.
///
/// A Chrome package gets `chrome-extension://`, a Firefox package gets
/// `moz-extension://`. Both are answered by the same token-scoped asset table.
pub fn extension_url(token: &str, firefox: bool) -> String {
    format!("{}://{token}/", extension_scheme(firefox))
}

/// Whether `scheme` is one of the extension schemes the asset table answers.
pub fn is_extension_scheme(scheme: &str) -> bool {
    EXTENSION_SCHEMES.contains(&scheme)
}

/// The protocol registry Servo needs to load the extension schemes.
///
/// `servo-net` blocks a request whose scheme it does not know as mixed content
/// when the document is trustworthy, which every `https` and loopback document
/// is. Each handler is marked secure, so that check passes, and fetchable, so a
/// page script may also `fetch()` its own files (Ruffle loads its WebAssembly
/// module that way).
pub fn registry(assets: Arc<Assets>) -> ProtocolRegistry {
    let mut registry = ProtocolRegistry::default();
    for scheme in EXTENSION_SCHEMES {
        if let Err(error) = registry.register(
            scheme,
            AssetProtocol {
                assets: assets.clone(),
            },
        ) {
            tracing::warn!(?error, scheme, "extension scheme not registered");
        }
    }
    registry
}

/// Answers extension-scheme loads from the asset table.
struct AssetProtocol {
    assets: Arc<Assets>,
}

impl ProtocolHandler for AssetProtocol {
    fn load(
        &self,
        request: &mut Request,
        _done_chan: &mut DoneChannel,
        _context: &FetchContext,
    ) -> Pin<Box<dyn Future<Output = Response> + Send + '_>> {
        let url = request.current_url();
        let response = match self.assets.serve(url.as_str()) {
            Some(reply) => {
                let mut response =
                    Response::new(url, ResourceFetchTiming::new(request.timing_type()));
                *response.body.lock() = ResponseBody::Done(reply.body);
                if let Ok(value) = http::HeaderValue::from_str(reply.mime) {
                    response
                        .headers
                        .insert(http::header::CONTENT_TYPE, value);
                }
                // The token in the address is the permission, so any page that
                // has the address may read the file.
                if let Ok(value) = http::HeaderValue::from_str("*") {
                    response
                        .headers
                        .insert(http::header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
                }
                if let Ok(value) = http::HeaderValue::from_str("no-store") {
                    response
                        .headers
                        .insert(http::header::CACHE_CONTROL, value);
                }
                response.status = HttpStatus::from(
                    http::StatusCode::from_u16(reply.status)
                        .unwrap_or(http::StatusCode::NOT_FOUND),
                );
                response
            }
            None => Response::network_error(NetworkError::ResourceLoadError(
                "no such extension file".into(),
            )),
        };
        Box::pin(std::future::ready(response))
    }

    fn is_fetchable(&self) -> bool {
        true
    }

    fn is_secure(&self) -> bool {
        true
    }
}

/// The answer to one asset URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// `200`, `403` or `404`.
    pub status: u16,
    pub mime: &'static str,
    pub body: Vec<u8>,
}

impl Reply {
    fn error(status: u16) -> Self {
        Self {
            status,
            mime: "text/plain; charset=utf-8",
            body: match status {
                403 => b"not web accessible".to_vec(),
                _ => b"no such extension file".to_vec(),
            },
        }
    }
}

/// One registered directory.
struct Grant {
    tab_id: u64,
    directory: PathBuf,
    files: Vec<String>,
}

/// The directories the page may read, by token.
#[derive(Default)]
pub struct Assets {
    grants: Mutex<HashMap<String, Grant>>,
}

impl Assets {
    pub fn new() -> Self {
        Self::default()
    }

    /// Lets the page of `tab_id` read `files` from `directory` under `token`.
    ///
    /// `files` are the manifest's web accessible resource patterns (`*` is a
    /// wildcard). A second registration of the same token replaces the first.
    pub fn register(
        &self,
        tab_id: u64,
        token: &str,
        directory: &str,
        files: &[String],
    ) -> Result<(), String> {
        if !token_is_valid(token) {
            return Err("the token must be 32 hex characters".into());
        }
        if directory.is_empty() || directory.len() > 4096 {
            return Err("the directory is empty or too long".into());
        }
        if files.len() > MAX_FILES {
            return Err(format!("more than {MAX_FILES} files"));
        }
        if files.iter().any(|file| !path_is_safe(file.trim_start_matches('/'))) {
            return Err("a file pattern is not a relative path".into());
        }
        let grant = Grant {
            tab_id,
            directory: PathBuf::from(directory),
            files: files.to_vec(),
        };
        let mut grants = self.grants.lock().map_err(|_| "the asset table is poisoned")?;
        grants.insert(token.to_string(), grant);
        Ok(())
    }

    /// Drops every grant of one tab. A closed tab serves nothing.
    pub fn forget_tab(&self, tab_id: u64) {
        if let Ok(mut grants) = self.grants.lock() {
            grants.retain(|_, grant| grant.tab_id != tab_id);
        }
    }

    /// Drops one grant, when its document is gone.
    pub fn forget(&self, token: &str) {
        if let Ok(mut grants) = self.grants.lock() {
            grants.remove(token);
        }
    }

    /// How many grants are live. Used by the tests and the log.
    pub fn len(&self) -> usize {
        self.grants.lock().map(|grants| grants.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The answer for `url`, or `None` when the URL is not an asset URL.
    ///
    /// An asset URL with an unknown token, an unsafe path or a file the
    /// manifest did not make web accessible gets `403` or `404`; it is never
    /// passed to the network.
    pub fn serve(&self, url: &str) -> Option<Reply> {
        let path = asset_path(url)?;
        let Some((token, file)) = path.split_once('/') else {
            return Some(Reply::error(404));
        };
        if !token_is_valid(token) || !path_is_safe(file) {
            return Some(Reply::error(404));
        }
        let Ok(grants) = self.grants.lock() else {
            return Some(Reply::error(404));
        };
        let Some(grant) = grants.get(token) else {
            return Some(Reply::error(404));
        };
        if !grant
            .files
            .iter()
            .any(|pattern| glob_matches(pattern.trim_start_matches('/'), file))
        {
            return Some(Reply::error(403));
        }
        let target = grant.directory.join(file);
        match read_capped(&target) {
            Some(body) => Some(Reply {
                status: 200,
                mime: mime_for(file),
                body,
            }),
            None => Some(Reply::error(404)),
        }
    }
}

/// The `token/file` part of an asset URL, or `None` when the URL is not one.
fn asset_path(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if is_extension_scheme(parsed.scheme()) {
        // The token is the host, so the URL looks like an extension URL to a
        // page script and no port or path prefix is needed.
        let token = parsed.host_str()?;
        let file = parsed.path().trim_start_matches('/');
        return Some(format!("{token}/{file}"));
    }
    if parsed.scheme() != "http" || parsed.host_str()? != "127.0.0.1" {
        return None;
    }
    if parsed.port() != Some(PORT) {
        return None;
    }
    let rest = parsed.path().strip_prefix("/x/")?;
    // A query or a fragment is not part of a file name.
    Some(rest.to_string())
}

/// Whether `text` is an asset token: 32 lowercase hex characters, the shape
/// [`crate::protocol`] and the app both use.
pub fn token_is_valid(token: &str) -> bool {
    token.len() == 32
        && token
            .chars()
            .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
}

/// Whether `path` is a plain relative path inside an extension directory.
pub fn path_is_safe(path: &str) -> bool {
    if path.is_empty() || path.len() > 1024 {
        return false;
    }
    if path.starts_with('/') || path.contains('\\') || path.contains(':') {
        return false;
    }
    path.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// A glob with `*` for any run of characters, including `/`, as the manifest
/// patterns use. `?` is a plain character.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    fn walk(pattern: &[u8], text: &[u8]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((b'*', rest)) => {
                // Try every split: the star may take no characters at all.
                (0..=text.len()).any(|index| walk(rest, &text[index..]))
            }
            Some((byte, rest)) => match text.split_first() {
                Some((next, tail)) if next == byte => walk(rest, tail),
                _ => false,
            },
        }
    }
    walk(pattern.as_bytes(), text.as_bytes())
}

/// The content type of a file, by its extension.
pub fn mime_for(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    match lower.rsplit('.').next() {
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("json") => "application/json",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("txt") | Some("md") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Reads `path` when it is a file no larger than [`MAX_ASSET_BYTES`].
fn read_capped(path: &Path) -> Option<Vec<u8>> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_ASSET_BYTES {
        return None;
    }
    std::fs::read(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("foxium-assets-{name}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("dist")).expect("directory");
        fs::write(root.join("dist/page.js"), "window.ext = 1;").expect("write");
        fs::write(root.join("secret.txt"), "no").expect("write");
        root
    }

    fn granted(root: &Path) -> Assets {
        let assets = Assets::new();
        assets
            .register(
                4,
                TOKEN,
                &root.to_string_lossy(),
                &["dist/*".to_string(), "/*.css".to_string()],
            )
            .expect("register");
        assets
    }

    #[test]
    fn a_granted_file_comes_back_with_its_type() {
        let root = scratch("serve");
        let assets = granted(&root);
        let reply = assets
            .serve(&format!("{}{}", base(TOKEN), "dist/page.js"))
            .expect("an asset url");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.mime, "text/javascript; charset=utf-8");
        assert_eq!(reply.body, b"window.ext = 1;");
        // `*` covers every character, as a manifest pattern does.
        fs::write(root.join("theme.css"), "body{}").expect("write");
        let reply = assets
            .serve(&format!("{}{}", base(TOKEN), "theme.css"))
            .expect("an asset url");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.mime, "text/css; charset=utf-8");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_extension_scheme_serves_the_same_file() {
        let root = scratch("scheme");
        let assets = granted(&root);
        let reply = assets
            .serve(&format!("{}{}", extension_base(TOKEN), "dist/page.js"))
            .expect("an extension url");
        assert_eq!(reply.status, 200);
        assert_eq!(reply.mime, "text/javascript; charset=utf-8");
        assert_eq!(reply.body, b"window.ext = 1;");
        assert_eq!(
            assets
                .serve("foxium-extension://deadbeefdeadbeefdeadbeefdeadbeef/dist/page.js")
                .expect("an extension url")
                .status,
            404
        );
        for scheme in [CHROME_EXTENSION_SCHEME, MOZ_EXTENSION_SCHEME] {
            let reply = assets
                .serve(&format!("{scheme}://{TOKEN}/dist/page.js"))
                .expect("a package extension url");
            assert_eq!(reply.status, 200, "{scheme} must serve the same file");
            assert_eq!(reply.body, b"window.ext = 1;");
        }
        assert_eq!(extension_scheme(false), CHROME_EXTENSION_SCHEME);
        assert_eq!(extension_scheme(true), MOZ_EXTENSION_SCHEME);
        assert_eq!(extension_url(TOKEN, false), format!("chrome-extension://{TOKEN}/"));
        assert_eq!(extension_url(TOKEN, true), format!("moz-extension://{TOKEN}/"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_outside_the_pattern_is_refused() {
        let root = scratch("refuse");
        let assets = granted(&root);
        let reply = assets
            .serve(&format!("{}{}", base(TOKEN), "secret.txt"))
            .expect("an asset url");
        assert_eq!(reply.status, 403);
        assert!(!reply.body.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unknown_token_or_a_traversal_is_refused() {
        let root = scratch("unknown");
        let assets = granted(&root);
        let other = "ffffffffffffffffffffffffffffffff";
        assert_eq!(
            assets
                .serve(&format!("{}{}", base(other), "dist/page.js"))
                .expect("an asset url")
                .status,
            404
        );
        // `..` never leaves the directory, even with a matching pattern.
        assert_eq!(
            assets
                .serve(&format!("{}{}", base(TOKEN), "dist/../../etc/passwd"))
                .expect("an asset url")
                .status,
            404
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn another_url_is_not_an_asset() {
        let assets = Assets::new();
        assert!(assets.serve("https://example.test/a.js").is_none());
        assert!(assets.serve("http://127.0.0.1:8080/x/abc").is_none());
        assert!(assets.serve("not a url").is_none());
    }

    #[test]
    fn a_closed_tab_serves_nothing() {
        let root = scratch("closed");
        let assets = granted(&root);
        assets.forget_tab(4);
        assert!(assets.is_empty());
        assert_eq!(
            assets
                .serve(&format!("{}{}", base(TOKEN), "dist/page.js"))
                .expect("an asset url")
                .status,
            404
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bad_registration_is_refused() {
        let root = scratch("bad");
        let assets = Assets::new();
        let directory = root.to_string_lossy().to_string();
        assert!(assets.register(4, "short", &directory, &[]).is_err());
        assert!(assets.register(4, TOKEN, "", &[]).is_err());
        assert!(
            assets
                .register(4, TOKEN, &directory, &["../escape.js".to_string()])
                .is_err()
        );
        assert!(assets.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn globs_cover_the_manifest_shapes() {
        assert!(glob_matches("dist/*.wasm", "dist/ruffle_web_bg.wasm"));
        assert!(glob_matches("*", "anything/at/all.js"));
        assert!(glob_matches("images/*", "images/icon.png"));
        assert!(!glob_matches("dist/*.wasm", "dist/ruffle.js"));
        assert!(!glob_matches("*.css", "a/b.css/x"));
    }

    #[test]
    fn mime_follows_the_extension() {
        assert_eq!(mime_for("a/b.wasm"), "application/wasm");
        assert_eq!(mime_for("A.PNG"), "image/png");
        assert_eq!(mime_for("noext"), "application/octet-stream");
    }
}
