//! Design tokens and the CSS provider.
//!
//! One CSS template (`style.css`) holds every rule. `theme.rs` holds the token
//! values for the dark and light theme. The template is rendered with the
//! tokens, so a theme switch replaces exactly one provider and no widget keeps
//! an old colour.
//!
//! Tokens are the tables in `docs/M2_UI_DESIGN.md` §3. Do not write a colour
//! into a rule that is not a token.

use std::cell::{Cell, RefCell};

use gtk4::prelude::*;

/// The CSS template. `${name}` is replaced with a token value.
const STYLE: &str = include_str!("style.css");

/// Which theme the user chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
    /// Follow the desktop theme name. Approximate: GTK 4.14 has no portable
    /// colour-scheme query, so this reads `GTK_THEME` and `gtk-theme-name`.
    System,
}

impl Theme {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::System];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::System => "System",
        }
    }
}

/// Colour values for one theme.
///
/// Every value is measured from the owner's artwork; the tables are in
/// `docs/M2_G2_5_BRANDING_RESULTS.md` §2. The light accent is the darkened
/// sunset orange, because white text and white controls need 4.5:1 on it.
struct Tokens {
    window_bg: &'static str,
    tabbar_bg: &'static str,
    tab_active: &'static str,
    toolbar_bg: &'static str,
    field_bg: &'static str,
    field_border: &'static str,
    border: &'static str,
    separator: &'static str,
    text: &'static str,
    text_muted: &'static str,
    text_dim: &'static str,
    accent: &'static str,
    accent_hover: &'static str,
    accent_soft: &'static str,
    on_accent: &'static str,
    sky: &'static str,
    gold: &'static str,
    leaf: &'static str,
    error: &'static str,
    ok: &'static str,
    warn: &'static str,
    hover: &'static str,
    pressed: &'static str,
    page_bg: &'static str,
    shadow: &'static str,
}

impl Tokens {
    const fn dark() -> Self {
        Self {
            window_bg: "#0F141A",
            tabbar_bg: "#111820",
            tab_active: "#1E2731",
            toolbar_bg: "#151C23",
            field_bg: "#0B1015",
            field_border: "#26313B",
            border: "#26313B",
            separator: "#1F2830",
            text: "#F4F1EA",
            text_muted: "#A9B2B9",
            text_dim: "#77828B",
            accent: "#FF7A41",
            accent_hover: "#FF8F5C",
            accent_soft: "#3A2317",
            on_accent: "#1B1208",
            sky: "#66A0EB",
            gold: "#F4A82F",
            leaf: "#5A8A41",
            error: "#FF6B5E",
            ok: "#6FBF7F",
            warn: "#F4A82F",
            hover: "#282E35",
            pressed: "#363C42",
            page_bg: "#0F141A",
            shadow: "#000000",
        }
    }

    const fn light() -> Self {
        Self {
            window_bg: "#F4F1EA",
            tabbar_bg: "#EBE5D8",
            tab_active: "#FFFFFF",
            toolbar_bg: "#FFFFFF",
            field_bg: "#FBF8F2",
            field_border: "#D8D1C2",
            border: "#D8D1C2",
            separator: "#E4DDCF",
            text: "#1B1A15",
            text_muted: "#5E5A50",
            text_dim: "#8A8478",
            accent: "#B8441F",
            accent_hover: "#9E3A19",
            accent_soft: "#F7E2D3",
            on_accent: "#FFFFFF",
            sky: "#2A63B4",
            gold: "#9A6A10",
            leaf: "#2F7D45",
            error: "#B3362A",
            ok: "#2F7D45",
            warn: "#9A6A10",
            hover: "#F2F2F2",
            pressed: "#E8E8E8",
            page_bg: "#F4F1EA",
            shadow: "#000000",
        }
    }

    fn pairs(&self) -> [(&'static str, &'static str); 25] {
        [
            ("window_bg", self.window_bg),
            ("tabbar_bg", self.tabbar_bg),
            ("tab_active", self.tab_active),
            ("toolbar_bg", self.toolbar_bg),
            ("field_bg", self.field_bg),
            ("field_border", self.field_border),
            ("border", self.border),
            ("separator", self.separator),
            ("text", self.text),
            ("text_muted", self.text_muted),
            ("text_dim", self.text_dim),
            ("accent", self.accent),
            ("accent_hover", self.accent_hover),
            ("accent_soft", self.accent_soft),
            ("on_accent", self.on_accent),
            ("sky", self.sky),
            ("gold", self.gold),
            ("leaf", self.leaf),
            ("error", self.error),
            ("ok", self.ok),
            ("warn", self.warn),
            ("hover", self.hover),
            ("pressed", self.pressed),
            ("page_bg", self.page_bg),
            ("shadow", self.shadow),
        ]
    }
}

/// Fills the template with one token set.
fn render(tokens: &Tokens) -> String {
    let mut css = STYLE.to_string();
    for (name, value) in tokens.pairs() {
        css = css.replace(&format!("${{{name}}}"), value);
    }
    css
}

/// Holds the active provider and applies a theme to one window.
pub struct ThemeManager {
    provider: RefCell<Option<gtk4::CssProvider>>,
    mode: Cell<Theme>,
    dark: Cell<bool>,
}

impl ThemeManager {
    pub fn new() -> Self {
        Self {
            provider: RefCell::new(None),
            mode: Cell::new(Theme::Dark),
            dark: Cell::new(true),
        }
    }

    pub fn mode(&self) -> Theme {
        self.mode.get()
    }

    /// The page background as `0xRRGGBB`, so the empty engine surface matches
    /// the page area before anything is painted.
    pub fn page_background(&self) -> u32 {
        if self.dark.get() {
            0x0F141A
        } else {
            0xF4F1EA
        }
    }

    /// Applies `mode` to `window`. The old provider is removed first, so the new
    /// colours replace the old ones without a restart.
    pub fn apply(&self, mode: Theme, window: &gtk4::ApplicationWindow) {
        self.mode.set(mode);

        let dark = match mode {
            Theme::Dark => true,
            Theme::Light => false,
            Theme::System => system_prefers_dark(),
        };

        self.dark.set(dark);
        let tokens = if dark { Tokens::dark() } else { Tokens::light() };
        let provider = gtk4::CssProvider::new();
        provider.load_from_data(&render(&tokens));

        if let Some(display) = gtk4::gdk::Display::default() {
            if let Some(old) = self.provider.borrow_mut().take() {
                gtk4::style_context_remove_provider_for_display(&display, &old);
            }
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
        *self.provider.borrow_mut() = Some(provider);

        // GTK's own widgets (dialogs, switches, scrollbars) follow this flag.
        if let Some(settings) = gtk4::Settings::default() {
            settings.set_gtk_application_prefer_dark_theme(dark);
        }

        window.remove_css_class("light");
        window.remove_css_class("dark");
        window.add_css_class(if dark { "dark" } else { "light" });
    }
}

/// Best-effort desktop preference. Not a measured value: documented as approximate.
fn system_prefers_dark() -> bool {
    if let Ok(theme) = std::env::var("GTK_THEME") {
        return theme.to_lowercase().contains("dark");
    }

    gtk4::Settings::default()
        .and_then(|settings| settings.gtk_theme_name())
        .map(|name| name.to_lowercase().contains("dark"))
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_leaves_no_placeholder() {
        for tokens in [Tokens::dark(), Tokens::light()] {
            let css = render(&tokens);
            assert!(
                !css.contains("${"),
                "every token must be replaced before the CSS is loaded"
            );
            assert!(css.contains(tokens.accent), "the accent token reaches the CSS");
        }
    }

    #[test]
    fn dark_and_light_use_different_backgrounds() {
        let dark = render(&Tokens::dark());
        let light = render(&Tokens::light());
        assert_ne!(dark, light);
        assert!(dark.contains("#0F141A"));
        assert!(light.contains("#F4F1EA"));
        assert!(dark.contains("#FF7A41"), "the sunset accent reaches the CSS");
        assert!(light.contains("#B8441F"), "the light accent is the darker one");
    }

    #[test]
    fn every_theme_has_a_label() {
        for theme in Theme::ALL {
            assert!(!theme.label().is_empty());
        }
    }
}
