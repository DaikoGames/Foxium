//! Browser chrome: every widget that is not the page.
//!
//! The chrome holds no Servo type. It talks to the engine only through
//! [`crate::engine_client`] messages, which arrive in stage G3.

pub mod bookmarks_bar;
// G7.2: the extension action buttons and their overflow menu.
pub mod extensions_bar;
pub mod menu;
pub mod page_menu;
pub mod page_tools;
pub mod status_bar;
pub mod tab_strip;
pub mod toolbar;
pub mod widgets;
