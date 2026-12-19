//! Foxium engine facade.
//!
//! This is the only crate in the workspace that links a web engine.
//! The rest of the browser talks to [`engine::Engine`] and never to Servo.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(feature = "engine-servo")]
pub mod engine;

/// The Servo preferences that Foxium uses, for `ServoBuilder::preferences`.
///
/// Each entry turns on a real implementation inside Servo 0.8 that Servo leaves
/// off by default. The interface is only exposed to web content when the
/// preference is on, so without it a page sees the feature as missing. No shim
/// and no page-specific code is involved.
///
/// - `dom_fontface_enabled`: the CSS Font Loading API. Makes
///   `FontFaceSet.add`, `delete`, `clear`, `load` and the setlike operations
///   available. It cannot add `check()` or `status`, which Servo 0.8 does not
///   implement at all.
/// - `dom_intersection_observer_enabled`: `IntersectionObserver` and
///   `IntersectionObserverEntry`, implemented in `servo-script`. YouTube runs
///   itself through it (`initVisibilityObserver` throws without it).
/// - `dom_indexeddb_enabled` (G8): `IndexedDB`, implemented in `servo-script`
///   with a `servo-storage` backend. Servo leaves it off; a page then sees no
///   `window.indexedDB` at all, which breaks most applications that store data.
/// - `dom_storage_manager_api_enabled` (G8): `navigator.storage.estimate()` and
///   `persisted()`. `persist()` still needs a permission flow the embedder does
///   not have yet; it rejects, which is the honest answer.
/// `dom_webgl2_enabled` is deliberately **not** set. G8.2 measured both sides:
/// Servo's WebGL 2 works for a plain page (GLSL ES 3.00, vertex array objects,
/// `texStorage2D`, readback), but its WebGL 2 extension set is minimal
/// (`OES_texture_float_linear` and `WEBGL_debug_renderer_info` only). A renderer
/// that needs more, such as Ruffle's wgpu path, then creates a context and draws
/// nothing: the Ruffle movie went black the moment WebGL 2 became visible, and
/// came back when it was hidden again. WebGL 1 does not have that defect, so it
/// is on and WebGL 2 stays behind this preference until the missing extensions
/// exist. See docs/G8_M2_RESULTS.md section 5.
/// `layout_css_container_queries_enabled` is deliberately **not** set. G8
/// measured it: Stylo parses `container-type` and `@container`, but
/// `servo-layout` 0.8 has no container-query code at all, so the rule never
/// applies and the page keeps its base style. Turning the preference on would
/// advertise a feature that cannot work; the probe stays in
/// `tests/compat_platform.rs` so the limit is visible and fails the day it
/// changes.
///
/// Each preference names a real implementation inside Servo that Foxium now
/// reaches; none of them is a shim. The browser tests in
/// `tests/compat_platform.rs` prove each one on a local page.
///
/// The builder replaces the global preferences with this value, so it must be
/// given to every `ServoBuilder`, not only set in the global store.
#[cfg(feature = "engine-servo")]
pub fn platform_preferences() -> servo::Preferences {
    let mut preferences = servo::Preferences::default();
    preferences.dom_fontface_enabled = true;
    preferences.dom_intersection_observer_enabled = true;
    preferences.dom_indexeddb_enabled = true;
    preferences.dom_storage_manager_api_enabled = true;
    // G8.3: `navigator.permissions`. Without it a page cannot ask the browser
    // what it knows, and every permission-gated API has no entry point. The
    // browser still owns the answer: `request()` reaches Foxium's prompt, and a
    // feature the browser cannot deliver is refused there.
    preferences.dom_permissions_enabled = true;
    // G8.4: `navigator.clipboard` and its `readText`/`writeText` methods exist
    // only with this pref. The interface is also `[SecureContext]`, so it stays
    // hidden on a plain http origin. The browser answers every read through its
    // own permission service and writes the real system clipboard (see
    // `docs/G8_M4_RESULTS.md`).
    preferences.dom_async_clipboard_enabled = true;
    // G8.5: `Notification` and `navigator.geolocation`. Both are implemented
    // in `servo-script` and both are hidden without their preference. The
    // browser answers the permission through its own service and the desktop
    // work goes to the app: a real notification and GeoClue (see
    // `docs/G8_M5_RESULTS.md`). Servo's own test position stays off, so a page
    // never receives invented coordinates.
    preferences.dom_notification_enabled = true;
    preferences.dom_geolocation_enabled = true;
    preferences.dom_geolocation_test_position_enabled = false;
    preferences.dom_webgl2_enabled = false;
    // G8 M8: the remaining preferences that enable finished, tested code.
    // Each one is exercised from a local page in `tests/compat_preferences.rs`
    // and the full inventory is in `docs/G8_M8_PREFERENCE_AUDIT.md`.
    //
    // Constructable stylesheets work in a document and a ShadowRoot. The
    // ordering patch in `vendor/servo-script` makes constructed sheets come
    // after document sheets, as CSSOM requires.
    preferences.dom_adoptedstylesheet_enabled = true;
    // OffscreenCanvas works on the main thread, including encode and bitmap
    // transfer, and in a Worker for a fresh OffscreenCanvas. A placeholder
    // canvas still cannot be transferred to a Worker in Servo 0.8.
    preferences.dom_offscreen_canvas_enabled = true;
    // The async HTML tokenizer parses documents on its own thread. Markup,
    // scripts, templates, declarative shadow roots and meta charset are
    // tested; late encoding indicators from the tokenizer are not applied.
    preferences.dom_servoparser_async_html_tokenizer_enabled = true;
    // Variable fonts and `font-variation-settings` change glyph shaping and are
    // visible in variable-font fixtures.
    preferences.layout_css_font_variations_enabled = true;
    // `backdrop-filter` reaches WebRender and blurs pixels behind an element.
    preferences.layout_css_backdrop_filter_enabled = true;
    // Largest Contentful Paint entries reach PerformanceObserver.
    preferences.largest_contentful_paint_enabled = true;
    // Deliberately left off in M8: `dom_cookiestore_enabled` (Secure-only
    // cookies cannot be stored on loopback HTTP, and deletion/change-event
    // support is incomplete), `layout_css_writing_mode_enabled` (Stylo parses
    // `writing-mode` but layout keeps horizontal metrics), and the remaining
    // unfinished or unintegrated preferences listed in the M8 audit.
    preferences
}

/// G5.6: the extension files a page loads. The engine answers them itself, so
/// a page never needs a private URL scheme that Servo 0.8 cannot load.
pub mod assets;

/// G7.2: the address rules the engine applies before a network load. The
/// Developer tools Network view and the extension network service both send
/// their rules as one ordered list of these lines.
pub mod rules;
/// G8.6: the response metadata of the network stack, bounded and one-way.
#[cfg(feature = "engine-servo")]
pub mod observe;

/// The versioned, bounded control protocol between app and host.
pub mod protocol;
/// G8.5: one position as the protocol carries it, re-exported so the app does
/// not need to name the protocol module for it.
pub use protocol::GeoPosition;
/// The app side: spawn, handshake, supervise, stop.
pub mod host_client;

#[cfg(feature = "engine-servo")]
pub use servo;

/// The host side. Linux only: abstract sockets, PDEATHSIG, X11 reparenting.
#[cfg(target_os = "linux")]
pub mod host;

/// Directory name under the platform data directory.
const PROFILE_DIR_NAME: &str = "foxium";

/// Directory mode for the profile: owner only.
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Makes a profile directory private to its owner.
#[cfg(unix)]
fn restrict_permissions(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(PRIVATE_DIR_MODE))
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot set mode {PRIVATE_DIR_MODE:o} on {}: {error}",
                    directory.display()
                ),
            )
        })
}

/// Platforms without Unix modes need no permission change.
#[cfg(not(unix))]
fn restrict_permissions(_directory: &Path) -> io::Result<()> {
    Ok(())
}

/// Directory under the profile that holds the engine's own persistent data.
const ENGINE_DIR_NAME: &str = "servo";

/// Where the browser keeps its files.
///
/// Three directories are kept apart on purpose:
///
/// - [`data_dir`](Self::data_dir): persistent user data. Never cleared at start.
/// - [`cache_dir`](Self::cache_dir): disposable data. Safe to delete at any time.
/// - [`engine_dir`](Self::engine_dir): the engine's own storage. Servo appends
///   `clientstorage/<profile>/` to the path it is given as its config directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineConfig {
    /// Profile root: history, extension store, settings.
    pub data_dir: PathBuf,
    /// Reserved for the network cache. Separate so that it can be cleared alone.
    pub cache_dir: PathBuf,
    /// Directory handed to the engine as its config directory.
    pub engine_dir: PathBuf,
}

impl EngineConfig {
    /// Opens the default profile for the logged-in user.
    ///
    /// Data follows the XDG data directory; the cache follows the XDG cache
    /// directory, so a cache clear or a backup can treat them differently.
    pub fn open() -> io::Result<Self> {
        let data_root = dirs::data_dir().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no data directory found")
        })?;
        let cache_root = dirs::cache_dir()
            .unwrap_or_else(|| data_root.join(PROFILE_DIR_NAME).join("cache"));

        Self::new(
            data_root.join(PROFILE_DIR_NAME),
            cache_root.join(PROFILE_DIR_NAME),
        )
    }

    /// Opens a profile at `root` and creates the directories it needs.
    ///
    /// The cache goes under `root/cache`. Use [`open`](Self::open) for the
    /// platform locations, and this function for tests and for a portable
    /// profile.
    pub fn at(root: &Path) -> io::Result<Self> {
        Self::new(root.to_path_buf(), root.join("cache"))
    }

    /// The directory the engine must use for its own persistent storage.
    ///
    /// It must exist before the engine starts. Servo falls back to a temporary
    /// directory when it is not given one, and that temporary directory is
    /// deleted when the browser exits, so history and site storage are lost.
    pub fn servo_config_dir(&self) -> &Path {
        &self.engine_dir
    }

    fn new(data_dir: PathBuf, cache_dir: PathBuf) -> io::Result<Self> {
        let engine_dir = data_dir.join(ENGINE_DIR_NAME);

        for directory in [&data_dir, &cache_dir, &engine_dir] {
            std::fs::create_dir_all(directory).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot create {}: {error}", directory.display()),
                )
            })?;
            // The profile holds history, cookies and site storage. Only the
            // logged-in user may read it (spike review S1-6).
            restrict_permissions(directory)?;
        }

        Ok(Self {
            data_dir,
            cache_dir,
            engine_dir,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile root that no other test uses.
    fn scratch_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "foxium-{}-{}-{name}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }

    #[test]
    fn at_creates_the_data_cache_and_engine_directories() {
        let root = scratch_dir("config");
        let _ = std::fs::remove_dir_all(&root);

        let config = EngineConfig::at(&root).expect("profile opens");

        assert!(config.data_dir.is_dir(), "data directory exists");
        assert!(config.cache_dir.is_dir(), "cache directory exists");
        assert!(config.engine_dir.is_dir(), "engine directory exists");
        assert_eq!(config.data_dir, root);
        assert_eq!(config.cache_dir, root.join("cache"));
        assert_eq!(config.engine_dir, root.join(ENGINE_DIR_NAME));
        assert_eq!(config.servo_config_dir(), config.engine_dir);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn at_keeps_the_data_of_an_existing_profile() {
        let root = scratch_dir("existing");
        let _ = std::fs::remove_dir_all(&root);

        let first = EngineConfig::at(&root).expect("first open");
        let marker = first.data_dir.join("bookmarks.json");
        std::fs::write(&marker, b"[]").expect("marker written");
        let engine_marker = first.engine_dir.join("marker");
        std::fs::write(&engine_marker, b"keep").expect("engine marker written");

        let second = EngineConfig::at(&root).expect("second open");

        assert_eq!(first, second);
        assert!(marker.is_file(), "existing data survives a second open");
        assert!(engine_marker.is_file(), "existing engine data survives");
        assert_eq!(
            std::fs::read(&marker).expect("marker reads"),
            b"[]",
            "existing data is not overwritten"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn at_creates_a_nested_profile_that_does_not_exist() {
        let root = scratch_dir("nested").join("a").join("b");
        let _ = std::fs::remove_dir_all(&root);
        assert!(!root.exists(), "the profile root starts missing");

        let config = EngineConfig::at(&root).expect("nested profile opens");

        assert!(config.data_dir.is_dir());
        assert!(config.cache_dir.is_dir());
        assert!(config.engine_dir.is_dir());

        let _ = std::fs::remove_dir_all(scratch_dir("nested"));
    }

    #[cfg(unix)]
    #[test]
    fn profile_directories_are_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;

        let root = scratch_dir("mode");
        let _ = std::fs::remove_dir_all(&root);

        let config = EngineConfig::at(&root).expect("profile opens");

        for directory in [&config.data_dir, &config.cache_dir, &config.engine_dir] {
            let mode = std::fs::metadata(directory)
                .expect("metadata reads")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "{} must be owner-only", directory.display());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_is_outside_the_data_directory_when_the_caller_asks() {
        let data = scratch_dir("split-data");
        let cache = scratch_dir("split-cache");
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&cache);

        let config = EngineConfig::new(data.clone(), cache.clone()).expect("profile opens");

        assert_eq!(config.data_dir, data);
        assert_eq!(config.cache_dir, cache);
        assert!(
            !config.cache_dir.starts_with(&config.data_dir),
            "cache can be cleared without touching user data"
        );

        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&cache);
    }
}
