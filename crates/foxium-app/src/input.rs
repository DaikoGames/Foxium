//! Key mapping from GTK 4 to `input_key` frames.
//!
//! G2 forwards keys only while the page has the focus. Browser shortcuts are
//! consumed by the capture-phase controller first, so they never reach this
//! module (`M2_INPUT_AND_HOST.md` §1.5).
//!
//! G4.1 fixed the modifier handling. A modifier key is now a named key with its
//! own code (`Shift` / `ShiftLeft`), not a character, and the shift state is a
//! separate bit in [`modifiers`]. Before this change, pressing Shift+A in a
//! page typed `Shift_LA`: the Shift key down arrived as the character
//! `Shift_L`, the page inserted that text, and then `A` followed.
//!
//! `text` holds the character a key would insert. The window drops it when
//! Ctrl or Alt is held, so Ctrl+A copies instead of typing `a`.
//!
//! IME, dead keys and non-Latin layouts are only partly handled: a dead key
//! arrives as the GDK name (`dead_acute`) and its composition needs the input
//! method, which G4.1 does not implement. This is a known limitation in
//! `docs/M2_G4_1_RESULTS.md`.

use gtk4::gdk;

/// Modifier bits of `input_key`, least significant first.
pub mod modifier {
    // One table, in the protocol crate, so the two sides cannot drift.
    pub use foxium_engine::protocol::modifiers::*;
}

/// One key event as the protocol carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyStroke {
    /// The DOM `key` value: `a`, `A`, `Shift`, `Enter`, `F5`.
    pub key: String,
    /// The DOM `code` value: `KeyA`, `ShiftLeft`, `Digit1`.
    pub code: String,
    /// The character this key inserts, if any.
    pub text: Option<String>,
}

/// Packs the GDK modifier state into the protocol bits.
///
/// Shift, Ctrl, Alt and Super come from their own masks, and Caps Lock is
/// `LOCK_MASK`.
///
/// GTK 4 does not expose the X11 masks for Num Lock (`MOD2`) or AltGr
/// (`MOD5`), so those two bits are set by [`modifier_bits`] from the key state
/// instead. See the limitations in `docs/M2_G4_1_RESULTS.md`.
pub fn modifiers(state: gdk::ModifierType) -> u32 {
    let mut bits = 0;
    if state.contains(gdk::ModifierType::SHIFT_MASK) {
        bits |= modifier::SHIFT;
    }
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        bits |= modifier::CONTROL;
    }
    if state.contains(gdk::ModifierType::ALT_MASK) {
        bits |= modifier::ALT;
    }
    if state.contains(gdk::ModifierType::SUPER_MASK) {
        bits |= modifier::SUPER;
    }
    if state.contains(gdk::ModifierType::LOCK_MASK) {
        bits |= modifier::CAPS_LOCK;
    }
    bits
}

/// The modifier bits for one event, including AltGr from the key state.
///
/// Brackets on many European layouts need AltGr, and a page asks for it with
/// `event.getModifierState("AltGraph")`. GTK reports the key as
/// `ISO_Level3_Shift` without a mask, so the window remembers that it is down.
pub fn modifier_bits(state: gdk::ModifierType, alt_graph_down: bool) -> u32 {
    let mut bits = modifiers(state);
    if alt_graph_down {
        bits |= modifier::ALT_GRAPH;
    }
    bits
}

/// The text a page may receive for this stroke.
///
/// A browser does not insert text while Ctrl or Alt is held: Ctrl+A is a
/// selection, not a letter. Shift, Caps Lock and AltGr still type.
pub fn page_text(stroke: &KeyStroke, state: gdk::ModifierType) -> Option<String> {
    if state.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK) {
        return None;
    }
    stroke.text.clone()
}

/// The pressed-key set, so a repeated press is reported as `repeat` and a
/// release only goes out for a key that went down.
///
/// Keys are tracked by code, because the two Shift keys share the key name
/// `Shift` but are different keys.
#[derive(Debug, Default)]
pub struct Pressed {
    codes: Vec<String>,
}

impl Pressed {
    /// True when this press is the auto-repeat of a key that is already down.
    pub fn press(&mut self, stroke: &KeyStroke) -> bool {
        if self.codes.iter().any(|code| *code == stroke.code) {
            return true;
        }
        self.codes.push(stroke.code.clone());
        false
    }

    /// Removes one key. False means the release is a duplicate and is dropped.
    pub fn release(&mut self, stroke: &KeyStroke) -> bool {
        match self.codes.iter().position(|code| *code == stroke.code) {
            Some(index) => {
                self.codes.remove(index);
                true
            }
            None => false,
        }
    }

    pub fn clear(&mut self) {
        self.codes.clear();
    }
}

/// Maps one GDK key to `key`, `code` and the text it would insert.
///
/// Navigation keys, editing keys, function keys, modifier keys and lock keys
/// get their DOM names, so the engine does not have to know GDK. Printable keys
/// keep their character as `key` and get the DOM `code` of the physical key.
pub fn map(keyval: gdk::Key) -> KeyStroke {
    let name = keyval.name().map(|name| name.to_string()).unwrap_or_default();

    let named: Option<(&str, &str)> = match name.as_str() {
        "Escape" => Some(("Escape", "Escape")),
        "Tab" => Some(("Tab", "Tab")),
        // GDK reports Shift+Tab as ISO_Left_Tab. The engine expects a Tab with
        // the SHIFT modifier bit, like a browser.
        "ISO_Left_Tab" => Some(("Tab", "Tab")),
        "BackSpace" => Some(("Backspace", "Backspace")),
        "Return" => Some(("Enter", "Enter")),
        "KP_Enter" => Some(("Enter", "NumpadEnter")),
        "Delete" => Some(("Delete", "Delete")),
        "Insert" => Some(("Insert", "Insert")),
        "Home" => Some(("Home", "Home")),
        "End" => Some(("End", "End")),
        "Page_Up" => Some(("PageUp", "PageUp")),
        "Page_Down" => Some(("PageDown", "PageDown")),
        "Left" => Some(("ArrowLeft", "ArrowLeft")),
        "Right" => Some(("ArrowRight", "ArrowRight")),
        "Up" => Some(("ArrowUp", "ArrowUp")),
        "Down" => Some(("ArrowDown", "ArrowDown")),
        "Menu" => Some(("ContextMenu", "ContextMenu")),
        "Print" => Some(("PrintScreen", "PrintScreen")),
        "Pause" => Some(("Pause", "Pause")),
        // Modifier and lock keys: a name and a code, never a character.
        "Shift_L" => Some(("Shift", "ShiftLeft")),
        "Shift_R" => Some(("Shift", "ShiftRight")),
        "Control_L" => Some(("Control", "ControlLeft")),
        "Control_R" => Some(("Control", "ControlRight")),
        "Alt_L" => Some(("Alt", "AltLeft")),
        "Alt_R" => Some(("Alt", "AltRight")),
        "Meta_L" => Some(("Meta", "MetaLeft")),
        "Meta_R" => Some(("Meta", "MetaRight")),
        "Super_L" => Some(("Meta", "MetaLeft")),
        "Super_R" => Some(("Meta", "MetaRight")),
        "Hyper_L" => Some(("Meta", "MetaLeft")),
        "Hyper_R" => Some(("Meta", "MetaRight")),
        "ISO_Level3_Shift" => Some(("AltGraph", "AltRight")),
        "ISO_Level5_Shift" => Some(("AltGraph", "AltRight")),
        "Caps_Lock" => Some(("CapsLock", "CapsLock")),
        "Num_Lock" => Some(("NumLock", "NumLock")),
        "Scroll_Lock" => Some(("ScrollLock", "ScrollLock")),
        "space" => Some((" ", "Space")),
        _ => None,
    };

    if let Some((key, code)) = named {
        let text = if key == " " {
            Some(" ".to_string())
        } else {
            None
        };
        return KeyStroke {
            key: key.into(),
            code: code.into(),
            text,
        };
    }

    // Function keys are named keys in the DOM, with the name as their code.
    if let Some(number) = name.strip_prefix('F') {
        if let Ok(index) = number.parse::<u8>() {
            if (1..=24).contains(&index) {
                return KeyStroke {
                    key: name.clone(),
                    code: name,
                    text: None,
                };
            }
        }
    }

    let text = keyval.to_unicode().filter(|character| !character.is_control());
    match text {
        Some(character) => KeyStroke {
            key: character.to_string(),
            code: dom_code(&name, character),
            text: Some(character.to_string()),
        },
        None => KeyStroke {
            code: dom_code(&name, '\0'),
            key: name.clone(),
            text: None,
        },
    }
}

/// The DOM `code` of a printable key.
///
/// Letters and digits are derived from the character. The punctuation names are
/// GDK's, which split into a base name and a shifted variant (`1` and `exclam`),
/// so both spellings of a key give the same code.
fn dom_code(name: &str, character: char) -> String {
    if character.is_ascii_alphabetic() {
        return format!("Key{}", character.to_ascii_uppercase());
    }
    if character.is_ascii_digit() {
        return format!("Digit{character}");
    }

    let code = match name {
        "exclam" | "1" => "Digit1",
        "at" | "2" => "Digit2",
        "numbersign" | "3" => "Digit3",
        "dollar" | "4" => "Digit4",
        "percent" | "5" => "Digit5",
        "asciicircum" | "6" => "Digit6",
        "ampersand" | "7" => "Digit7",
        "asterisk" | "8" => "Digit8",
        "parenleft" | "9" => "Digit9",
        "parenright" | "0" => "Digit0",
        "minus" | "underscore" => "Minus",
        "equal" | "plus" => "Equal",
        "bracketleft" | "braceleft" => "BracketLeft",
        "bracketright" | "braceright" => "BracketRight",
        "backslash" | "bar" => "Backslash",
        "semicolon" | "colon" => "Semicolon",
        "apostrophe" | "quotedbl" => "Quote",
        "grave" | "asciitilde" => "Backquote",
        "comma" | "less" => "Comma",
        "period" | "greater" => "Period",
        "slash" | "question" => "Slash",
        // A key GDK knows but this table does not: the GDK name is stable and
        // better than an empty code.
        other => return other.to_string(),
    };
    code.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> gdk::Key {
        gdk::Key::from_name(name).unwrap_or_else(|| panic!("{name} is a key"))
    }

    #[test]
    fn shift_a_is_the_letter_a_with_the_shift_flag() {
        // GTK reports the shifted character as the key value.
        let stroke = map(key("A"));
        assert_eq!(stroke.key, "A");
        assert_eq!(stroke.code, "KeyA");
        assert_eq!(stroke.text.as_deref(), Some("A"));
        assert_eq!(modifiers(gdk::ModifierType::SHIFT_MASK), modifier::SHIFT);
    }

    #[test]
    fn shift_never_becomes_part_of_the_key_name() {
        for name in ["Shift_L", "Shift_R"] {
            let stroke = map(key(name));
            assert_eq!(stroke.key, "Shift");
            assert_eq!(
                stroke.code,
                if name.ends_with('L') {
                    "ShiftLeft"
                } else {
                    "ShiftRight"
                }
            );
            assert_eq!(stroke.text, None);
            assert!(!stroke.key.contains('_'));
        }
    }

    #[test]
    fn every_modifier_key_is_a_named_key() {
        let cases = [
            ("Control_L", "Control", "ControlLeft"),
            ("Control_R", "Control", "ControlRight"),
            ("Alt_L", "Alt", "AltLeft"),
            ("Alt_R", "Alt", "AltRight"),
            ("Super_L", "Meta", "MetaLeft"),
            ("Caps_Lock", "CapsLock", "CapsLock"),
            ("Num_Lock", "NumLock", "NumLock"),
            ("Scroll_Lock", "ScrollLock", "ScrollLock"),
            ("ISO_Level3_Shift", "AltGraph", "AltRight"),
        ];
        for (gdk_name, dom_key, code) in cases {
            let stroke = map(key(gdk_name));
            assert_eq!(stroke.key, dom_key, "{gdk_name}");
            assert_eq!(stroke.code, code, "{gdk_name}");
            assert_eq!(stroke.text, None, "{gdk_name}");
        }
    }

    #[test]
    fn shifted_digits_keep_the_digit_code() {
        assert_eq!(map(key("exclam")).key, "!");
        assert_eq!(map(key("exclam")).code, "Digit1");
        assert_eq!(map(key("asciitilde")).code, "Backquote");
        assert_eq!(map(key("7")).code, "Digit7");
    }

    #[test]
    fn punctuation_keeps_a_stable_code() {
        assert_eq!(map(key("comma")).code, "Comma");
        assert_eq!(map(key("less")).code, "Comma");
        assert_eq!(map(key("slash")).code, "Slash");
        assert_eq!(map(key("question")).code, "Slash");
        assert_eq!(map(key("space")).key, " ");
        assert_eq!(map(key("space")).code, "Space");
    }

    #[test]
    fn function_keys_are_named_keys() {
        assert_eq!(map(key("F1")).key, "F1");
        assert_eq!(map(key("F1")).code, "F1");
        assert_eq!(map(key("F12")).key, "F12");
        assert_eq!(map(key("F12")).text, None);
    }

    #[test]
    fn escape_tab_and_backspace_have_dom_names() {
        assert_eq!(map(key("Escape")).key, "Escape");
        assert_eq!(map(key("Tab")).key, "Tab");
        assert_eq!(map(key("BackSpace")).key, "Backspace");
        assert_eq!(map(key("BackSpace")).text, None);
        assert_eq!(map(key("ISO_Left_Tab")).key, "Tab");
        assert_eq!(map(key("ISO_Left_Tab")).code, "Tab");
    }

    #[test]
    fn navigation_keys_have_dom_names() {
        assert_eq!(map(key("Left")).key, "ArrowLeft");
        assert_eq!(map(key("Down")).key, "ArrowDown");
        assert_eq!(map(key("Page_Up")).key, "PageUp");
        assert_eq!(map(key("Home")).key, "Home");
        assert_eq!(map(key("KP_Enter")).code, "NumpadEnter");
    }

    #[test]
    fn ctrl_and_alt_suppress_typing_but_shift_does_not() {
        let stroke = map(key("a"));
        assert_eq!(
            page_text(&stroke, gdk::ModifierType::CONTROL_MASK),
            None,
            "Ctrl+A must not type"
        );
        assert_eq!(
            page_text(&stroke, gdk::ModifierType::ALT_MASK),
            None,
            "Alt+A must not type"
        );
        assert_eq!(
            page_text(&stroke, gdk::ModifierType::SHIFT_MASK).as_deref(),
            Some("a")
        );
        assert_eq!(
            page_text(&stroke, gdk::ModifierType::empty()).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn modifiers_pack_into_protocol_bits() {
        let state = gdk::ModifierType::SHIFT_MASK
            | gdk::ModifierType::CONTROL_MASK
            | gdk::ModifierType::ALT_MASK;
        assert_eq!(
            modifiers(state),
            modifier::SHIFT | modifier::CONTROL | modifier::ALT
        );
        assert_eq!(modifiers(gdk::ModifierType::empty()), 0);
        assert_eq!(
            modifiers(gdk::ModifierType::SUPER_MASK),
            modifier::SUPER
        );
        assert_eq!(
            modifiers(gdk::ModifierType::LOCK_MASK),
            modifier::CAPS_LOCK
        );
        assert_eq!(
            modifier_bits(gdk::ModifierType::empty(), true),
            modifier::ALT_GRAPH
        );
        assert_eq!(
            modifier_bits(gdk::ModifierType::LOCK_MASK, false),
            modifier::CAPS_LOCK
        );
    }

    #[test]
    fn a_repeat_is_not_a_new_press_and_a_second_release_is_dropped() {
        let mut pressed = Pressed::default();
        let a = map(key("a"));
        let shift = map(key("Shift_L"));

        assert!(!pressed.press(&shift));
        assert!(!pressed.press(&a));
        assert!(pressed.press(&a), "a second press of a is a repeat");

        assert!(pressed.release(&a), "the release goes out once");
        assert!(!pressed.release(&a), "a duplicate release is dropped");
        assert!(
            pressed.release(&shift),
            "the left Shift release goes out"
        );
        assert!(!pressed.release(&map(key("Shift_R"))));
    }

    #[test]
    fn the_two_shift_keys_are_tracked_apart() {
        let mut pressed = Pressed::default();
        assert!(!pressed.press(&map(key("Shift_L"))));
        assert!(!pressed.press(&map(key("Shift_R"))), "the right one is new");
        assert!(pressed.release(&map(key("Shift_L"))));
        assert!(pressed.release(&map(key("Shift_R"))));
    }

    #[test]
    fn press_and_release_order_is_kept_for_a_word() {
        let mut pressed = Pressed::default();
        let mut sent = Vec::new();
        for name in ["H", "e", "l", "l", "o"] {
            let stroke = map(key(name));
            pressed.press(&stroke);
            sent.push(stroke.key.clone());
            pressed.release(&stroke);
        }
        assert_eq!(sent.join(""), "Hello");
        assert!(pressed.codes.is_empty(), "no key is left stuck down");
    }
}
