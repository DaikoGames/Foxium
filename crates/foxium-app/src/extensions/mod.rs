//! G5: the Foxium extension system.
//!
//! Foxium owns its extension model; Servo 0.8 has no Chrome or Firefox
//! extension API. This module holds the parts that do not touch GTK:
//!
//! - [`manifest`]: parsing and validation of the Manifest V3 subset,
//! - [`registry`]: the persistent list of installed extensions,
//! - [`zip`]: safe extraction of a ZIP archive into an extension directory.
//!
//! The execution side (injection into pages, the `chrome.*` bridge, the
//! Extension Manager window) lives in [`crate::extension_host`] and
//! [`crate::views::extensions`].
//!
//! See `docs/M2_G5_EXTENSION_ARCHITECTURE.md` for the design and the honest
//! limits of what Servo 0.8 allows.

pub mod bridge;
// G5.1: the two official package formats and the stores that distribute them.
pub mod crx;
pub mod install;
// G7.2: the data of the browser integration services (menus, alarms, scripts).
pub mod integration;
pub mod manifest;
// G7.2: the extension network rule service.
pub mod network;
// G8 M7: the webRequest event data with one stable request identity.
pub mod web_request;
// G6.5: required, optional and approved permissions of one extension.
pub mod permissions;
// G6.4: a JavaScript context of the browser's own, for extension backgrounds.
pub mod realm;
pub mod registry;
pub mod runtime;
pub mod store;
pub mod update;
pub mod version;
pub mod xpi;
pub mod zip;

pub use registry::{InstalledExtension, InstallSource, Registry};
