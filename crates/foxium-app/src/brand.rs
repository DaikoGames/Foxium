//! The approved Foxium logo, embedded in the binary.
//!
//! The PNG files in `assets/` are cut from the owner's artwork by
//! `docs/branding/make_transparent_assets.py`. They are compiled into the
//! executable, so the logo needs no file at run time and no network.
//!
//! Every copy keeps the artwork's own edge and an alpha channel: nothing draws
//! a cream or white card behind the fox.

use std::sync::OnceLock;

use gtk4::gio::prelude::FileExt;
use gtk4::{gdk, glib, IconTheme, Image, Window};

/// The 512 px transparent logo. The largest place that shows it is 96 px
/// (startup and About), so 512 is enough and keeps the binary smaller. GTK
/// scales it down with a good filter for the 24 px header mark.
const LOGO_512: &[u8] = include_bytes!("../assets/foxium-logo-512.png");

/// The icon theme tree, for the window icon and the About dialog.
const ICON_TREE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icons");

/// The icon name inside that tree.
pub const ICON_NAME: &str = "org.foxium.Foxium";

static LOGO: OnceLock<Option<gdk::Texture>> = OnceLock::new();

/// The logo as a texture, decoded once.
fn texture() -> Option<&'static gdk::Texture> {
    LOGO.get_or_init(|| {
        let bytes = glib::Bytes::from_static(LOGO_512);
        match gdk::Texture::from_bytes(&bytes) {
            Ok(texture) => Some(texture),
            Err(error) => {
                tracing::error!(%error, "cannot decode the embedded logo");
                None
            }
        }
    })
    .as_ref()
}

/// The logo at `size` logical pixels, or an empty image if the PNG cannot be
/// decoded. The caller places it; it never draws a background.
pub fn logo(size: i32) -> Image {
    let image = Image::new();
    if let Some(texture) = texture() {
        image.set_paintable(Some(texture));
        image.set_pixel_size(size);
    }
    image
}

/// Makes the icon name resolvable and sets it for every window.
/// Call once, after GTK has a display.
pub fn install_icon_theme() {
    if let Some(display) = gdk::Display::default() {
        let theme = IconTheme::for_display(&display);
        theme.add_search_path(ICON_TREE);
        // Evidence for the results file: the name resolves to a real PNG.
        let icon = theme.lookup_icon(
            ICON_NAME,
            &[],
            64,
            1,
            gtk4::TextDirection::Ltr,
            gtk4::IconLookupFlags::empty(),
        );
        match icon.file().and_then(|file| file.path()) {
            Some(path) => tracing::info!(path = %path.display(), "window icon resolved"),
            None => tracing::warn!(ICON_NAME, "window icon not found in the icon theme"),
        }
    }
    Window::set_default_icon_name(ICON_NAME);
}
