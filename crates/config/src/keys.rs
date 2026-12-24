//! `keys { … }` — the TUI's configurable key bindings.
//!
//! A [`KeyAction`] is one named command the main session screen (or the app
//! around it) understands. Each action has a default chord (or several
//! defaults) and can be rebound in KDL:
//!
//! ```kdl
//! keys {
//!     command-menu "Ctrl+K"
//!     history-search "Ctrl+R" "Ctrl+Shift+R"
//!     cycle-variant          // no chords: the action is unbound
//! }
//! ```
//!
//! An action absent from the section keeps its defaults; an action named with
//! no chord arguments is unbound. A node with several chord strings replaces
//! the action's defaults with all of them. Overlay-local keys, text-editing
//! chords, and navigation keys are deliberately not part of this section —
//! only the named actions below are customisable.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::BitOr;

/// The modifiers a key chord can require.
///
/// `super_key` is Command on macOS, the Windows key on Windows, and Super on
/// other Unix-like systems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

impl KeyModifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: false,
    };
    pub const CTRL: Self = Self {
        ctrl: true,
        ..Self::NONE
    };
    pub const ALT: Self = Self {
        alt: true,
        ..Self::NONE
    };
    pub const SHIFT: Self = Self {
        shift: true,
        ..Self::NONE
    };
    pub const SUPER: Self = Self {
        super_key: true,
        ..Self::NONE
    };

    /// Combines two modifier sets. `const` so the default chord tables can
    /// spell combinations like `Ctrl+Alt`.
    pub const fn or(self, other: Self) -> Self {
        Self {
            ctrl: self.ctrl || other.ctrl,
            alt: self.alt || other.alt,
            shift: self.shift || other.shift,
            super_key: self.super_key || other.super_key,
        }
    }
}

impl BitOr for KeyModifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        self.or(rhs)
    }
}

/// The key part of a [`KeyChord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    /// A character key. ASCII letters are normalized to lowercase; Shift is
    /// carried by [`KeyModifiers::shift`] instead of by the character's case.
    Char(char),
    Enter,
    Escape,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    /// F1–F35.
    Function(u8),
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Char(' ') => f.write_str("Space"),
            Self::Char(c) => write!(f, "{c}"),
            Self::Enter => f.write_str("Enter"),
            Self::Escape => f.write_str("Esc"),
            Self::Tab => f.write_str("Tab"),
            Self::BackTab => f.write_str("BackTab"),
            Self::Backspace => f.write_str("Backspace"),
            Self::Delete => f.write_str("Del"),
            Self::Insert => f.write_str("Ins"),
            Self::Home => f.write_str("Home"),
            Self::End => f.write_str("End"),
            Self::PageUp => f.write_str("PgUp"),
            Self::PageDown => f.write_str("PgDn"),
            Self::Up => f.write_str("↑"),
            Self::Down => f.write_str("↓"),
            Self::Left => f.write_str("←"),
            Self::Right => f.write_str("→"),
            Self::Function(n) => write!(f, "F{n}"),
        }
    }
}

/// One key combination: modifiers plus the key they apply to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KeyChord {
    pub modifiers: KeyModifiers,
    pub key: Key,
}

impl KeyChord {
    pub const fn new(modifiers: KeyModifiers, key: Key) -> Self {
        Self { modifiers, key }
    }

    const fn ctrl(key: Key) -> Self {
        Self::new(KeyModifiers::CTRL, key)
    }

    const fn ctrl_alt(key: Key) -> Self {
        Self::new(KeyModifiers::CTRL.or(KeyModifiers::ALT), key)
    }

    const fn ctrl_shift(key: Key) -> Self {
        Self::new(KeyModifiers::CTRL.or(KeyModifiers::SHIFT), key)
    }

    const fn alt(key: Key) -> Self {
        Self::new(KeyModifiers::ALT, key)
    }

    const fn alt_shift(key: Key) -> Self {
        Self::new(KeyModifiers::ALT.or(KeyModifiers::SHIFT), key)
    }

    /// Parses a chord spelling such as `"Ctrl+Shift+V"`, `"Alt+Left"`, or
    /// `"F5"`.
    ///
    /// Modifier names and key names are case-insensitive, arrows accept both
    /// `"Left"` and `"←"`, and a bare single character names that key.
    /// Uppercase letters do not imply Shift: `"Ctrl+T"` and `"Ctrl+Shift+T"`
    /// are distinct, and write Shift explicitly for the latter.
    pub fn parse(text: &str) -> Result<Self, KeyParseError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(KeyParseError::new("a key chord must not be empty"));
        }
        let (mod_text, key_text) = if text == "+" {
            ("", "+")
        } else if let Some(rest) = text.strip_suffix("++") {
            (rest, "+")
        } else if let Some((mods, key)) = text.rsplit_once('+') {
            (mods, key)
        } else {
            ("", text)
        };

        let mut modifiers = KeyModifiers::NONE;
        if !mod_text.is_empty() {
            for raw in mod_text.split('+') {
                let token = raw.trim();
                let (name, flag) = match token.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => ("Ctrl", KeyModifiers::CTRL),
                    "alt" | "opt" | "option" => ("Alt", KeyModifiers::ALT),
                    "shift" => ("Shift", KeyModifiers::SHIFT),
                    "super" | "cmd" | "command" | "win" | "meta" => ("Super", KeyModifiers::SUPER),
                    "" => {
                        return Err(KeyParseError::new(format!("empty modifier in `{text}`")));
                    }
                    _ => {
                        return Err(KeyParseError::new(format!(
                            "unknown modifier `{token}` in `{text}` (expected Ctrl, Alt, Shift, or Super)"
                        )));
                    }
                };
                let duplicate = match flag {
                    f if f == KeyModifiers::CTRL => modifiers.ctrl,
                    f if f == KeyModifiers::ALT => modifiers.alt,
                    f if f == KeyModifiers::SHIFT => modifiers.shift,
                    _ => modifiers.super_key,
                };
                if duplicate {
                    return Err(KeyParseError::new(format!(
                        "duplicate modifier `{name}` in `{text}`"
                    )));
                }
                modifiers = modifiers.or(flag);
            }
        }

        Ok(Self {
            modifiers,
            key: parse_key(key_text)?,
        })
    }
}

fn parse_key(token: &str) -> Result<Key, KeyParseError> {
    let token = token.trim();
    if token.is_empty() {
        return Err(KeyParseError::new("missing key after `+`"));
    }
    let lower = token.to_ascii_lowercase();
    let key = match lower.as_str() {
        "enter" | "return" => Key::Enter,
        "esc" | "escape" => Key::Escape,
        "tab" => Key::Tab,
        "backtab" | "back-tab" => Key::BackTab,
        "backspace" | "bs" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "insert" | "ins" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "pgup" => Key::PageUp,
        "pagedown" | "pgdn" => Key::PageDown,
        "up" | "↑" => Key::Up,
        "down" | "↓" => Key::Down,
        "left" | "←" => Key::Left,
        "right" | "→" => Key::Right,
        "space" => Key::Char(' '),
        _ => {
            if let Some(rest) = lower.strip_prefix('f')
                && let Ok(n) = rest.parse::<u8>()
                && (1..=35).contains(&n)
            {
                Key::Function(n)
            } else if token.chars().count() == 1 {
                let c = token
                    .chars()
                    .next()
                    .ok_or_else(|| KeyParseError::new("missing key"))?;
                Key::Char(c.to_ascii_lowercase())
            } else {
                return Err(KeyParseError::new(format!(
                    "unknown key `{token}` (expected a character, an arrow, Enter, Esc, Tab, Space, a named key, or F1–F35)"
                )));
            }
        }
    };
    Ok(key)
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.alt {
            f.write_str("Alt+")?;
        }
        if self.modifiers.shift {
            f.write_str("Shift+")?;
        }
        if self.modifiers.super_key {
            f.write_str("Super+")?;
        }
        match self.key {
            // Hints spell modified letters in uppercase (`Ctrl+C`, not
            // `Ctrl+c`); a bare `g` stays lowercase.
            Key::Char(c) if self.modifiers != KeyModifiers::NONE && c.is_ascii_lowercase() => {
                write!(f, "{}", c.to_ascii_uppercase())
            }
            key => write!(f, "{key}"),
        }
    }
}

/// Why a key chord spelling could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyParseError {
    message: String,
}

impl KeyParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for KeyParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for KeyParseError {}

/// One customisable TUI action.
///
/// The names are the KDL node names under `keys { … }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KeyAction {
    /// Quit when the composer is empty and nothing is selected.
    Quit,
    /// Copy the selected input or chat text.
    Copy,
    /// Clear the composer draft.
    ClearInput,
    /// Cut the selected composer text.
    Cut,
    /// Open the command menu.
    CommandMenu,
    /// Open session history search.
    HistorySearch,
    /// Cycle the active model's reasoning-effort variant.
    CycleVariant,
    /// Switch to the previous configured scene.
    ScenePrev,
    /// Switch to the next configured scene.
    SceneNext,
    /// Switch to the previous tab.
    TabPrev,
    /// Switch to the next tab.
    TabNext,
    /// Jump to the first tab.
    Tab1,
    /// Jump to the second tab.
    Tab2,
    /// Jump to the third tab.
    Tab3,
    /// Jump to the fourth tab.
    Tab4,
    /// Jump to the fifth tab.
    Tab5,
    /// Jump to the sixth tab.
    Tab6,
    /// Jump to the seventh tab.
    Tab7,
    /// Jump to the eighth tab.
    Tab8,
    /// Jump to the ninth tab.
    Tab9,
    /// Read an image off the system clipboard and attach it.
    AttachClipboard,
    /// Open the focused block's subagent drawer, or the newest one.
    ToggleDrawer,
    /// Collapse or expand the sidebar.
    SidebarToggle,
    /// Recall the latest steered prompt into the composer.
    RecallSteered,
    /// Recall the stacked steered prompts into the composer.
    RecallSteeredStack,
    /// Scroll the chat history up one wheel step (recalls the composer's
    /// prompt history first when it holds entries).
    ScrollUp,
    /// Scroll the chat history down one wheel step.
    ScrollDown,
    /// Scroll the chat history half a page toward the start.
    ScrollHalfUp,
    /// Scroll the chat history half a page toward the end.
    ScrollHalfDown,
    /// Scroll the chat history a full page toward the start.
    ScrollPageUp,
    /// Scroll the chat history a full page toward the end.
    ScrollPageDown,
}

impl KeyAction {
    /// Every action, in declaration order.
    pub const ALL: &'static [KeyAction] = &[
        Self::Quit,
        Self::Copy,
        Self::ClearInput,
        Self::Cut,
        Self::CommandMenu,
        Self::HistorySearch,
        Self::CycleVariant,
        Self::ScenePrev,
        Self::SceneNext,
        Self::TabPrev,
        Self::TabNext,
        Self::Tab1,
        Self::Tab2,
        Self::Tab3,
        Self::Tab4,
        Self::Tab5,
        Self::Tab6,
        Self::Tab7,
        Self::Tab8,
        Self::Tab9,
        Self::AttachClipboard,
        Self::ToggleDrawer,
        Self::SidebarToggle,
        Self::RecallSteered,
        Self::RecallSteeredStack,
        Self::ScrollUp,
        Self::ScrollDown,
        Self::ScrollHalfUp,
        Self::ScrollHalfDown,
        Self::ScrollPageUp,
        Self::ScrollPageDown,
    ];

    /// The jump-to-tab actions in tab-position order.
    pub const TAB_ACTIONS: [KeyAction; 9] = [
        Self::Tab1,
        Self::Tab2,
        Self::Tab3,
        Self::Tab4,
        Self::Tab5,
        Self::Tab6,
        Self::Tab7,
        Self::Tab8,
        Self::Tab9,
    ];

    /// The action's KDL node name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Copy => "copy",
            Self::ClearInput => "clear-input",
            Self::Cut => "cut",
            Self::CommandMenu => "command-menu",
            Self::HistorySearch => "history-search",
            Self::CycleVariant => "cycle-variant",
            Self::ScenePrev => "scene-prev",
            Self::SceneNext => "scene-next",
            Self::TabPrev => "tab-prev",
            Self::TabNext => "tab-next",
            Self::Tab1 => "tab-1",
            Self::Tab2 => "tab-2",
            Self::Tab3 => "tab-3",
            Self::Tab4 => "tab-4",
            Self::Tab5 => "tab-5",
            Self::Tab6 => "tab-6",
            Self::Tab7 => "tab-7",
            Self::Tab8 => "tab-8",
            Self::Tab9 => "tab-9",
            Self::AttachClipboard => "attach-clipboard",
            Self::ToggleDrawer => "toggle-drawer",
            Self::SidebarToggle => "sidebar-toggle",
            Self::RecallSteered => "recall-steered",
            Self::RecallSteeredStack => "recall-steered-stack",
            Self::ScrollUp => "scroll-up",
            Self::ScrollDown => "scroll-down",
            Self::ScrollHalfUp => "scroll-half-up",
            Self::ScrollHalfDown => "scroll-half-down",
            Self::ScrollPageUp => "scroll-page-up",
            Self::ScrollPageDown => "scroll-page-down",
        }
    }

    /// Looks up an action by its KDL node name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|action| action.name() == name)
    }

    /// The chords the action uses when the config does not mention it.
    pub fn default_chords(self) -> &'static [KeyChord] {
        const CTRL_C: &[KeyChord] = &[KeyChord::ctrl(Key::Char('c'))];
        const CTRL_X: &[KeyChord] = &[KeyChord::ctrl(Key::Char('x'))];
        const CTRL_M: &[KeyChord] = &[KeyChord::ctrl(Key::Char('m'))];
        const CTRL_R: &[KeyChord] = &[KeyChord::ctrl(Key::Char('r'))];
        const CTRL_T: &[KeyChord] = &[
            KeyChord::ctrl(Key::Char('t')),
            KeyChord::ctrl_shift(Key::Char('t')),
        ];
        const CTRL_ALT_LEFT: &[KeyChord] = &[KeyChord::ctrl_alt(Key::Left)];
        const CTRL_ALT_RIGHT: &[KeyChord] = &[KeyChord::ctrl_alt(Key::Right)];
        const ALT_LEFT: &[KeyChord] = &[KeyChord::alt(Key::Left)];
        const ALT_RIGHT: &[KeyChord] = &[KeyChord::alt(Key::Right)];
        const CTRL_1: &[KeyChord] = &[KeyChord::ctrl(Key::Char('1'))];
        const CTRL_2: &[KeyChord] = &[KeyChord::ctrl(Key::Char('2'))];
        const CTRL_3: &[KeyChord] = &[KeyChord::ctrl(Key::Char('3'))];
        const CTRL_4: &[KeyChord] = &[KeyChord::ctrl(Key::Char('4'))];
        const CTRL_5: &[KeyChord] = &[KeyChord::ctrl(Key::Char('5'))];
        const CTRL_6: &[KeyChord] = &[KeyChord::ctrl(Key::Char('6'))];
        const CTRL_7: &[KeyChord] = &[KeyChord::ctrl(Key::Char('7'))];
        const CTRL_8: &[KeyChord] = &[KeyChord::ctrl(Key::Char('8'))];
        const CTRL_9: &[KeyChord] = &[KeyChord::ctrl(Key::Char('9'))];
        const ATTACH_CLIPBOARD: &[KeyChord] = &[
            KeyChord::ctrl_shift(Key::Char('v')),
            KeyChord::alt_shift(Key::Char('v')),
        ];
        const CTRL_O: &[KeyChord] = &[KeyChord::ctrl(Key::Char('o'))];
        const CTRL_W: &[KeyChord] = &[KeyChord::ctrl(Key::Char('w'))];
        const ALT_UP: &[KeyChord] = &[KeyChord::alt(Key::Up)];
        const ALT_SHIFT_UP: &[KeyChord] = &[KeyChord::alt_shift(Key::Up)];
        const CTRL_N: &[KeyChord] = &[KeyChord::ctrl(Key::Char('n'))];
        const CTRL_P: &[KeyChord] = &[KeyChord::ctrl(Key::Char('p'))];
        const SCROLL_HALF_UP: &[KeyChord] = &[
            KeyChord::ctrl(Key::Char('u')),
            KeyChord::alt(Key::Char('v')),
        ];
        const SCROLL_HALF_DOWN: &[KeyChord] = &[
            KeyChord::ctrl(Key::Char('d')),
            KeyChord::ctrl(Key::Char('v')),
        ];
        const SCROLL_PAGE_UP: &[KeyChord] = &[KeyChord::ctrl(Key::Char('b'))];
        const SCROLL_PAGE_DOWN: &[KeyChord] = &[KeyChord::ctrl(Key::Char('f'))];
        match self {
            Self::Quit | Self::Copy | Self::ClearInput => CTRL_C,
            Self::Cut => CTRL_X,
            Self::CommandMenu => CTRL_M,
            Self::HistorySearch => CTRL_R,
            Self::CycleVariant => CTRL_T,
            Self::ScenePrev => CTRL_ALT_LEFT,
            Self::SceneNext => CTRL_ALT_RIGHT,
            Self::TabPrev => ALT_LEFT,
            Self::TabNext => ALT_RIGHT,
            Self::Tab1 => CTRL_1,
            Self::Tab2 => CTRL_2,
            Self::Tab3 => CTRL_3,
            Self::Tab4 => CTRL_4,
            Self::Tab5 => CTRL_5,
            Self::Tab6 => CTRL_6,
            Self::Tab7 => CTRL_7,
            Self::Tab8 => CTRL_8,
            Self::Tab9 => CTRL_9,
            Self::AttachClipboard => ATTACH_CLIPBOARD,
            Self::ToggleDrawer => CTRL_O,
            Self::SidebarToggle => CTRL_W,
            Self::RecallSteered => ALT_UP,
            Self::RecallSteeredStack => ALT_SHIFT_UP,
            Self::ScrollUp => CTRL_P,
            Self::ScrollDown => CTRL_N,
            Self::ScrollHalfUp => SCROLL_HALF_UP,
            Self::ScrollHalfDown => SCROLL_HALF_DOWN,
            Self::ScrollPageUp => SCROLL_PAGE_UP,
            Self::ScrollPageDown => SCROLL_PAGE_DOWN,
        }
    }
}

/// `keys { … }` — per-action overrides for the TUI's key bindings.
///
/// An action absent from `bindings` keeps its [`KeyAction::default_chords`];
/// an action mapped to an empty vector is unbound.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeysConfig {
    pub bindings: BTreeMap<KeyAction, Vec<KeyChord>>,
}

impl KeysConfig {
    /// The chords bound to `action` right now: the configured override when
    /// there is one, otherwise the action's defaults.
    pub fn chords(&self, action: KeyAction) -> &[KeyChord] {
        match self.bindings.get(&action) {
            Some(chords) => chords,
            None => action.default_chords(),
        }
    }

    /// Replaces an action's chords. An empty list unbinds it.
    pub fn set(&mut self, action: KeyAction, chords: Vec<KeyChord>) {
        self.bindings.insert(action, chords);
    }

    /// Unbinds an action.
    pub fn unbind(&mut self, action: KeyAction) {
        self.bindings.insert(action, Vec::new());
    }

    /// The first chord's display label, or `None` when the action is unbound.
    /// Footer hints show this label so a rebound key is reflected on screen.
    pub fn label(&self, action: KeyAction) -> Option<String> {
        self.chords(action).first().map(ToString::to_string)
    }

    /// Whether the config leaves every action at its default.
    pub fn is_default(&self) -> bool {
        self.bindings.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use crate::config_kdl;

    fn chord(text: &str) -> KeyChord {
        KeyChord::parse(text).unwrap_or_else(|e| panic!("`{text}` should parse: {e}"))
    }

    #[test]
    fn chords_parse_and_render_canonically() {
        assert_eq!(chord("Ctrl+C").to_string(), "Ctrl+C");
        assert_eq!(chord("ctrl + shift + v").to_string(), "Ctrl+Shift+V");
        assert_eq!(chord("Alt+Left").to_string(), "Alt+←");
        assert_eq!(chord("Alt+←").to_string(), "Alt+←");
        assert_eq!(chord("Ctrl+Alt+Right").to_string(), "Ctrl+Alt+→");
        assert_eq!(chord("F5").to_string(), "F5");
        assert_eq!(chord("Space").to_string(), "Space");
        assert_eq!(chord("Ctrl++").to_string(), "Ctrl++");
        assert_eq!(chord("+").to_string(), "+");
        assert_eq!(chord("Super+K").to_string(), "Super+K");
        assert_eq!(chord("Cmd+K"), chord("Super+K"));
    }

    #[test]
    fn chord_round_trips_through_display() {
        for text in [
            "Ctrl+C",
            "Ctrl+Shift+V",
            "Alt+Up",
            "Alt+Shift+Up",
            "Ctrl+Alt+←",
            "F12",
            "Space",
            "Ctrl++",
            "BackTab",
        ] {
            let parsed = chord(text);
            let rendered = parsed.to_string();
            assert_eq!(chord(&rendered), parsed, "round trip of `{text}`");
        }
    }

    #[test]
    fn letters_are_case_insensitive_without_implying_shift() {
        assert_eq!(chord("Ctrl+T"), chord("Ctrl+t"));
        assert_ne!(chord("Ctrl+T"), chord("Ctrl+Shift+T"));
    }

    #[test]
    fn invalid_chords_are_rejected() {
        for (text, needle) in [
            ("", "must not be empty"),
            ("Ctrl+", "missing key"),
            ("Hyper+K", "unknown modifier"),
            ("Ctrl+Ctrl+K", "duplicate modifier"),
            ("Ctrl+K+J", "unknown modifier"),
            ("F99", "unknown key"),
            ("Ctrl", "unknown key"),
        ] {
            let err = KeyChord::parse(text).unwrap_err();
            assert!(
                err.to_string().contains(needle),
                "`{text}` -> `{err}` should mention `{needle}`"
            );
        }
    }

    #[test]
    fn action_names_are_unique_and_round_trip() {
        let mut names: Vec<&str> = KeyAction::ALL.iter().map(|a| a.name()).collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count, "action names must be unique");
        for action in KeyAction::ALL {
            assert_eq!(KeyAction::from_name(action.name()), Some(*action));
        }
        assert_eq!(KeyAction::from_name("not-an-action"), None);
    }

    #[test]
    fn default_chords_round_trip_through_display() {
        for action in KeyAction::ALL {
            for default in action.default_chords() {
                let rendered = default.to_string();
                assert_eq!(
                    &chord(&rendered),
                    default,
                    "`{action:?}` default `{rendered}` must round-trip"
                );
            }
        }
    }

    #[test]
    fn overrides_replace_and_empty_unbinds() {
        let mut config = KeysConfig::default();
        assert_eq!(config.chords(KeyAction::CommandMenu), &[chord("Ctrl+M")]);
        config.set(KeyAction::CommandMenu, vec![chord("Ctrl+K")]);
        assert_eq!(config.chords(KeyAction::CommandMenu), &[chord("Ctrl+K")]);
        config.unbind(KeyAction::CommandMenu);
        assert!(config.chords(KeyAction::CommandMenu).is_empty());
        assert_eq!(config.label(KeyAction::CommandMenu), None);
        // Untouched actions keep their defaults.
        assert_eq!(config.chords(KeyAction::HistorySearch), &[chord("Ctrl+R")]);
    }

    #[test]
    fn keys_section_parses_overrides_and_unbinds() {
        let text = r#"
            keys {
                command-menu "Ctrl+K"
                history-search "Ctrl+R" "Ctrl+Shift+R"
                cycle-variant
            }
        "#;
        let parsed = config_kdl::from_kdl(text).unwrap();
        let keys = &parsed.keys;
        assert_eq!(
            keys.chords(KeyAction::CommandMenu),
            &[KeyChord::parse("Ctrl+K").unwrap()]
        );
        assert_eq!(
            keys.chords(KeyAction::HistorySearch),
            &[
                KeyChord::parse("Ctrl+R").unwrap(),
                KeyChord::parse("Ctrl+Shift+R").unwrap()
            ]
        );
        assert!(keys.chords(KeyAction::CycleVariant).is_empty());
        // An action the section does not mention keeps its default.
        assert_eq!(
            keys.chords(KeyAction::ToggleDrawer),
            KeyAction::ToggleDrawer.default_chords()
        );
    }

    #[test]
    fn keys_section_round_trips() {
        let text = r#"
            keys {
                command-menu "Ctrl+K"
                cycle-variant
                tab-1 "Alt+F1"
            }
        "#;
        let parsed = config_kdl::from_kdl(text).unwrap();
        let rendered = config_kdl::to_kdl(&parsed).unwrap();
        assert!(rendered.contains("keys {"), "{rendered}");
        assert!(
            rendered.contains("command-menu \"Ctrl+K\"")
                || rendered.contains("command-menu Ctrl+K"),
            "{rendered}"
        );
        assert!(rendered.contains("cycle-variant"), "{rendered}");
        assert!(
            rendered.contains("tab-1 \"Alt+F1\"") || rendered.contains("tab-1 Alt+F1"),
            "{rendered}"
        );
        let reparsed = config_kdl::from_kdl(&rendered).unwrap();
        assert_eq!(parsed, reparsed);
    }

    #[test]
    fn keys_section_is_omitted_at_defaults() {
        let rendered = config_kdl::to_kdl(&Config::default()).unwrap();
        assert!(!rendered.contains("keys"), "{rendered}");
    }

    #[test]
    fn keys_section_parse_errors() {
        for (text, needle) in [
            ("keys { bogus \"Ctrl+K\" }", "unknown key action"),
            ("keys \"Ctrl+K\"", "no positional arguments"),
            ("keys { command-menu \"NotAKey\" }", "unknown key"),
            ("keys { command-menu 42 }", "key chord strings"),
            ("keys { command-menu \"Ctrl+K\" \"Ctrl+K\" }", "duplicate"),
            (
                "keys {\n    command-menu \"Ctrl+K\"\n    command-menu \"Ctrl+J\"\n}",
                "duplicate",
            ),
            ("keys { command-menu \"Ctrl+K\" { } }", "takes no children"),
            (
                "keys { command-menu \"Ctrl+K\" x=1 }",
                "takes no properties",
            ),
        ] {
            let err = config_kdl::from_kdl(text).unwrap_err();
            assert!(
                err.to_string().contains(needle),
                "`{text}` -> `{err}` should mention `{needle}`"
            );
        }
    }

    #[test]
    fn keys_chain_merges_per_action() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global.kdl");
        let top = dir.path().join("shuvarie.kdl");
        std::fs::write(
            &global,
            r#"
            keys {
                command-menu "Ctrl+K"
                history-search "F3"
            }
        "#,
        )
        .unwrap();
        std::fs::write(&top, r#"keys { command-menu "Ctrl+J" }"#).unwrap();

        let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
        assert_eq!(
            config.keys.chords(KeyAction::CommandMenu),
            &[KeyChord::parse("Ctrl+J").unwrap()],
            "the local layer overrides its action"
        );
        assert_eq!(
            config.keys.chords(KeyAction::HistorySearch),
            &[KeyChord::parse("F3").unwrap()],
            "the global layer's other overrides survive"
        );
        assert_eq!(
            config.keys.chords(KeyAction::ToggleDrawer),
            KeyAction::ToggleDrawer.default_chords(),
            "unmentioned actions keep their defaults"
        );
    }
}
