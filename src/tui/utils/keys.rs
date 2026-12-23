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

use shuvarie_core::{Key, KeyAction, KeyChord, KeyModifiers, KeysConfig};
use termina::event::{KeyCode, KeyEvent, Modifiers};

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
#[allow(dead_code)]
#[inline]
pub fn ctrl_alt(key: &KeyEvent) -> bool {
    key.modifiers.contains(Modifiers::CONTROL | Modifiers::ALT)
}

/// Map ctrl+shift key
///
/// Match nice: -1
#[allow(dead_code)]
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
#[allow(dead_code)]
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

/// The TUI's resolved key bindings, backed by the config's `keys { … }`
/// section.
///
/// The config crate names actions and their chords; this wrapper matches them
/// against Termina key events and renders their labels for footer hints.
#[derive(Debug, Clone, Default)]
pub struct KeyMap {
    config: KeysConfig,
}

impl KeyMap {
    pub fn new(config: KeysConfig) -> Self {
        Self { config }
    }

    /// Whether `key` is bound to `action`.
    pub fn matches(&self, action: KeyAction, key: &KeyEvent) -> bool {
        self.config
            .chords(action)
            .iter()
            .any(|chord| chord_matches(chord, key))
    }

    /// The hint label for an action's first chord, or `None` when the action
    /// is unbound. The label is already in chord form (`Ctrl+M`), so callers
    /// pass it through [`hint_label`] for the platform's symbols.
    pub fn label(&self, action: KeyAction) -> Option<String> {
        self.config.label(action)
    }

    /// A combined label for a pair of actions that read best together, like
    /// `Alt+←/→` for the tab prev/next bindings. Falls back to `prev/next`
    /// when the two chords do not share a modifier prefix.
    pub fn pair_label(&self, prev: KeyAction, next: KeyAction) -> Option<String> {
        let a = self.config.chords(prev).first()?;
        let b = self.config.chords(next).first()?;
        if a == b {
            return Some(a.to_string());
        }
        let a_label = a.to_string();
        let b_label = b.to_string();
        if let (Some((a_prefix, a_key)), Some((b_prefix, b_key))) =
            (a_label.rsplit_once('+'), b_label.rsplit_once('+'))
            && a_prefix == b_prefix
        {
            return Some(format!("{a_prefix}+{a_key}/{b_key}"));
        }
        Some(format!("{a_label}/{b_label}"))
    }

    /// The 0-based tab position a `tab-1`…`tab-9` binding points at.
    pub fn tab_position(&self, key: &KeyEvent) -> Option<usize> {
        KeyAction::TAB_ACTIONS
            .iter()
            .position(|action| self.matches(*action, key))
    }
}

fn chord_matches(chord: &KeyChord, key: &KeyEvent) -> bool {
    let modifiers = key.modifiers;
    let event_modifiers = KeyModifiers {
        ctrl: modifiers.contains(Modifiers::CONTROL),
        alt: modifiers.contains(Modifiers::ALT),
        shift: modifiers.contains(Modifiers::SHIFT),
        super_key: modifiers.contains(Modifiers::SUPER),
    };
    if event_modifiers != chord.modifiers {
        return false;
    }
    match (chord.key, key.code) {
        (Key::Char(expected), KeyCode::Char(actual)) => normalize_char(actual) == expected,
        (Key::Enter, KeyCode::Enter) => true,
        (Key::Escape, KeyCode::Escape) => true,
        (Key::Tab, KeyCode::Tab) => true,
        (Key::BackTab, KeyCode::BackTab) => true,
        (Key::Backspace, KeyCode::Backspace) => true,
        (Key::Delete, KeyCode::Delete) => true,
        (Key::Insert, KeyCode::Insert) => true,
        (Key::Home, KeyCode::Home) => true,
        (Key::End, KeyCode::End) => true,
        (Key::PageUp, KeyCode::PageUp) => true,
        (Key::PageDown, KeyCode::PageDown) => true,
        (Key::Up, KeyCode::Up) => true,
        (Key::Down, KeyCode::Down) => true,
        (Key::Left, KeyCode::Left) => true,
        (Key::Right, KeyCode::Right) => true,
        (Key::Function(expected), KeyCode::Function(actual)) => expected == actual,
        _ => false,
    }
}

/// Terminal input reports an uppercase letter together with Shift; chord
/// matching treats the letter as its lowercase identity and keeps Shift in
/// the modifier set.
fn normalize_char(c: char) -> char {
    if c.is_ascii_uppercase() {
        c.to_ascii_lowercase()
    } else {
        c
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

    fn press(code: KeyCode, modifiers: Modifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn key_map_matches_default_chords() {
        use KeyAction::*;
        let map = KeyMap::default();
        assert!(map.matches(CommandMenu, &press(KeyCode::Char('m'), Modifiers::CONTROL)));
        assert!(!map.matches(
            CommandMenu,
            &press(KeyCode::Char('m'), Modifiers::CONTROL | Modifiers::ALT)
        ));
        // An uppercase letter under Shift matches the Shift chord, and the
        // plain chord still matches the lowercase form.
        assert!(map.matches(
            CycleVariant,
            &press(KeyCode::Char('T'), Modifiers::CONTROL | Modifiers::SHIFT)
        ));
        assert!(map.matches(CycleVariant, &press(KeyCode::Char('T'), Modifiers::CONTROL)));
        assert!(map.matches(
            AttachClipboard,
            &press(KeyCode::Char('v'), Modifiers::CONTROL | Modifiers::SHIFT)
        ));
        assert!(map.matches(
            AttachClipboard,
            &press(KeyCode::Char('v'), Modifiers::ALT | Modifiers::SHIFT)
        ));
        assert!(!map.matches(
            AttachClipboard,
            &press(KeyCode::Char('v'), Modifiers::CONTROL)
        ));
        assert!(map.matches(
            SceneNext,
            &press(KeyCode::Right, Modifiers::CONTROL | Modifiers::ALT)
        ));
        assert_eq!(
            map.tab_position(&press(KeyCode::Char('3'), Modifiers::CONTROL)),
            Some(2)
        );
        assert_eq!(
            map.tab_position(&press(KeyCode::Char('3'), Modifiers::ALT)),
            None
        );
    }

    #[test]
    fn key_map_labels_and_pair_labels() {
        let map = KeyMap::default();
        assert_eq!(map.label(KeyAction::CommandMenu).as_deref(), Some("Ctrl+M"));
        assert_eq!(
            map.pair_label(KeyAction::TabPrev, KeyAction::TabNext)
                .as_deref(),
            Some("Alt+←/→")
        );
        assert_eq!(
            map.pair_label(KeyAction::ScenePrev, KeyAction::SceneNext)
                .as_deref(),
            Some("Ctrl+Alt+←/→")
        );
    }

    #[test]
    fn key_map_honours_overrides_and_unbinds() {
        use KeyAction::*;
        let mut config = shuvarie_core::KeysConfig::default();
        config.set(
            CommandMenu,
            vec![shuvarie_core::KeyChord::parse("Ctrl+K").unwrap()],
        );
        config.unbind(Cut);
        let map = KeyMap::new(config);
        assert!(map.matches(CommandMenu, &press(KeyCode::Char('k'), Modifiers::CONTROL)));
        assert!(!map.matches(CommandMenu, &press(KeyCode::Char('m'), Modifiers::CONTROL)));
        assert_eq!(map.label(CommandMenu).as_deref(), Some("Ctrl+K"));
        // Unbound: no chords match and no hint label is produced.
        assert!(!map.matches(Cut, &press(KeyCode::Char('x'), Modifiers::CONTROL)));
        assert_eq!(map.label(Cut), None);
    }
}
