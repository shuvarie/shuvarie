//! Helper functions for mapping Termina keys
//!
//! NOTE:
//!
//! "Match nice" in function rustdoc (priority when used in match: -20 highest (matched first), 20 lowest (matched last))
//!
//! Ctrl is the primary modifier here, not Command: a terminal emulator owns
//! most Command chords on macOS (⌘C copies, ⌘Q quits the terminal), so
//! `Modifiers::SUPER` rarely reaches the app and the bindings stay on Ctrl.
//! [`hint_label`] renders those bindings with the Mac symbols — ⌃ Control,
//! ⌥ Option, ⇧ Shift — on macOS builds, and with the words everywhere else.

use std::borrow::Cow;

use termina::event::{KeyEvent, Modifiers};

/// Map ctrl key
///
/// Match nice: 0
#[inline]
pub fn ctrl(key: &KeyEvent) -> bool {
    key.modifiers.contains(Modifiers::CONTROL)
}

/// Map alt key
///
/// Match nice: 0
#[inline]
pub fn alt(key: &KeyEvent) -> bool {
    key.modifiers.contains(Modifiers::ALT)
}

/// Map ctrl+alt key
///
/// Match nice: -1
#[inline]
pub fn ctrl_alt(key: &KeyEvent) -> bool {
    key.modifiers.contains(Modifiers::CONTROL | Modifiers::ALT)
}

/// Map ctrl+shift key
///
/// Match nice: -1
#[inline]
pub fn ctrl_shift(key: &KeyEvent) -> bool {
    key.modifiers
        .contains(Modifiers::CONTROL | Modifiers::SHIFT)
}

/// Map ctrl+alt+shift key
///
/// Match nice: -2
#[allow(dead_code)]
#[inline]
pub fn ctrl_alt_shift(key: &KeyEvent) -> bool {
    key.modifiers
        .contains(Modifiers::CONTROL | Modifiers::SHIFT | Modifiers::ALT)
}

/// Map alt+shift key
///
/// Match nice: -1
#[inline]
pub fn alt_shift(key: &KeyEvent) -> bool {
    key.modifiers.contains(Modifiers::SHIFT | Modifiers::ALT)
}

/// The platform's label for a shortcut hint.
///
/// On macOS builds the leading modifier tokens are rewritten to Apple's
/// symbols in canonical order (⌃⌥⇧⌘) for the modifiers the bindings really
/// use: `Ctrl+C` becomes `⌃C`, `Ctrl+Shift+V` `⌃⇧V`, `Alt+↑` `⌥↑`, and
/// `Ctrl+Alt+←/→` `⌃⌥←/→`. Ctrl stays ⌃ rather than ⌘ because the bindings
/// listen for Control, not Command. Elsewhere the hint passes through
/// unchanged. Only leading `Modifier+` tokens are touched, so labels like
/// `Esc×2` or plain keys are never rewritten.
pub fn hint_label(hint: &str) -> Cow<'_, str> {
    if cfg!(target_os = "macos") {
        Cow::Owned(mac_hint_label(hint))
    } else {
        Cow::Borrowed(hint)
    }
}

fn mac_hint_label(hint: &str) -> String {
    let mut rest = hint;
    let mut control = false;
    let mut option = false;
    let mut shift = false;
    let mut command = false;
    while let Some((token, tail)) = rest.split_once('+') {
        match token {
            "Ctrl" | "Control" => control = true,
            "Alt" | "Option" | "Opt" => option = true,
            "Shift" => shift = true,
            "Cmd" | "Command" | "Super" => command = true,
            _ => return hint.to_string(),
        }
        rest = tail;
    }
    if !(control || option || shift || command) {
        return hint.to_string();
    }
    let mut label = String::new();
    if control {
        label.push('⌃');
    }
    if option {
        label.push('⌥');
    }
    if shift {
        label.push('⇧');
    }
    if command {
        label.push('⌘');
    }
    label.push_str(rest);
    label
}

#[cfg(test)]
mod tests {
    use super::*;
    use termina::event::KeyCode;

    fn key(code: KeyCode, modifiers: Modifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn control_chords_match_and_plain_keys_do_not() {
        assert!(ctrl(&key(KeyCode::Char('c'), Modifiers::CONTROL)));
        assert!(ctrl_shift(&key(
            KeyCode::Char('v'),
            Modifiers::CONTROL | Modifiers::SHIFT
        )));
        assert!(ctrl_alt(&key(
            KeyCode::Right,
            Modifiers::CONTROL | Modifiers::ALT
        )));
        assert!(ctrl_alt_shift(&key(
            KeyCode::Right,
            Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT
        )));
        assert!(!ctrl(&key(KeyCode::Char('c'), Modifiers::NONE)));
        assert!(!ctrl(&key(KeyCode::Char('c'), Modifiers::SUPER)));
        assert!(!ctrl_alt(&key(KeyCode::Right, Modifiers::CONTROL)));
    }

    #[test]
    fn alt_chords_need_alt() {
        assert!(alt(&key(KeyCode::Up, Modifiers::ALT)));
        assert!(alt_shift(&key(
            KeyCode::Up,
            Modifiers::ALT | Modifiers::SHIFT
        )));
        assert!(!alt(&key(KeyCode::Up, Modifiers::SHIFT)));
        assert!(!alt_shift(&key(KeyCode::Up, Modifiers::ALT)));
    }

    #[test]
    fn hint_labels_follow_platform() {
        #[cfg(target_os = "macos")]
        {
            assert_eq!(hint_label("Ctrl+C").as_ref(), "⌃C");
            assert_eq!(hint_label("Ctrl+Shift+V").as_ref(), "⌃⇧V");
            assert_eq!(hint_label("Ctrl+Alt+←/→").as_ref(), "⌃⌥←/→");
            assert_eq!(hint_label("Alt+↑").as_ref(), "⌥↑");
            assert_eq!(hint_label("Ctrl+↑↓").as_ref(), "⌃↑↓");
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(hint_label("Ctrl+C").as_ref(), "Ctrl+C");
            assert_eq!(hint_label("Ctrl+Shift+V").as_ref(), "Ctrl+Shift+V");
            assert_eq!(hint_label("Ctrl+Alt+←/→").as_ref(), "Ctrl+Alt+←/→");
            assert_eq!(hint_label("Alt+↑").as_ref(), "Alt+↑");
            assert_eq!(hint_label("Ctrl+↑↓").as_ref(), "Ctrl+↑↓");
        }
        assert_eq!(hint_label("Esc×2").as_ref(), "Esc×2");
        assert_eq!(hint_label("Enter").as_ref(), "Enter");
    }
}
