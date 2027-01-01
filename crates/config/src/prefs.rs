//! UI, notification, image, title, attachment, agent, retry, LSP and DB
//! preferences.

use std::path::PathBuf;

pub(crate) fn default_max_turns() -> usize {
    0
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SkillsConfig {
    pub disabled: bool,
    pub dirs: Vec<String>,
}

/// `default-providers { use id="<provider id>" … }` — the provider connection
/// preferred per connection type when a prompt names a model as
/// `<provider_kind>/<model>` (a custom command's `model` frontmatter). The
/// targeted connection type is read from the connection's own `kind` in
/// `connections.kdl`, so an entry keeps pointing at the right type as the
/// connection is edited. When unset (or no entry matches the type), the first
/// configured provider of that type is used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultProvidersConfig {
    /// Provider ids in declaration order; the last entry matching a
    /// connection type wins.
    pub use_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EmbeddingConfig {
    pub disabled: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub dimensions: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SidebarPref {
    /// Follow the terminal width: expanded at 80+ columns, collapsed below.
    #[default]
    Auto,
    Expanded,
    Collapsed,
}

/// Cap on the characters of a new session's built-in title
/// (`ui.title` `max-chars`).
pub(crate) const DEFAULT_TITLE_MAX_CHARS: usize = 30;

/// How a new session's title is drafted (`ui.title`). By default the title
/// is built in — a random "Adjective Noun" pair of medieval-fantasy words —
/// and no LLM is involved. `auto-gen` opts into LLM drafting — right after
/// the first user prompt creates the session, and on demand through the
/// `gen-title` command — while `llm { … }` only carries the settings for
/// those calls: each field defaults, `provider` to the active provider
/// connection, `model` to that provider's catalog default small model, and
/// `system_prompt` to the built-in title prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleConfig {
    /// Cap on the characters of the built-in title (the `max-chars`
    /// property).
    pub max_chars: usize,
    /// Draft the title with an LLM once the first user prompt creates the
    /// session (the `auto-gen` switch).
    pub auto_gen: bool,
    /// Provider connection name the title call runs on
    /// (`llm { provider … }`).
    pub provider: Option<String>,
    /// Model id the title call runs on (`llm { model … }`).
    pub model: Option<String>,
    /// System prompt for the title call (`llm { system-prompt … }`).
    pub system_prompt: Option<String>,
}

impl Default for TitleConfig {
    fn default() -> Self {
        Self {
            max_chars: DEFAULT_TITLE_MAX_CHARS,
            auto_gen: false,
            provider: None,
            model: None,
            system_prompt: None,
        }
    }
}

// The default notification sounds are per-platform, because the useful sound
// on each is the one the system itself ships: the desktop sound themes on Unix,
// the built-in alert tones on macOS, and the `Media` wavs on Windows. Each is a
// *preference list* rather than a single path, because more than one theme can
// provide a given event and a host need have only one of them installed. A
// platform with none of these lists nothing, which plays nothing, and the
// player skips any path that is not an existing file — so a default that
// guesses wrong is silent rather than an error, and never a failed turn.

/// The audio files `ui.notify` plays for a completed turn by default on Unix
/// systems other than macOS: the FreeDesktop sound theme's "complete" event,
/// shipped by `sound-theme-freedesktop` and installed by most desktops.
///
/// A single entry, but a list to match [`DEFAULT_NOTIFY_ERROR_SOUNDS`], so both
/// halves of a [`NotifyPrefs`] are read the same way.
#[cfg(all(unix, not(target_os = "macos")))]
pub const DEFAULT_NOTIFY_SOUNDS: &[&str] = &["/usr/share/sounds/freedesktop/stereo/complete.oga"];

/// The audio files `ui.notify` plays for a failed turn by default on Unix
/// systems other than macOS, in the order they are tried.
///
/// KDE's Ocean theme comes first: its "dialog-error" is the sound a Plasma
/// desktop actually plays for an error, and `ocean-sound-theme` installs it on
/// any distribution with Plasma. The FreeDesktop theme's error event follows,
/// for the many desktops that have that theme and not Ocean.
#[cfg(all(unix, not(target_os = "macos")))]
pub const DEFAULT_NOTIFY_ERROR_SOUNDS: &[&str] = &[
    "/usr/share/sounds/ocean/stereo/dialog-error.oga",
    "/usr/share/sounds/freedesktop/stereo/dialog-error.oga",
];

/// macOS keeps its alert tones in `/System/Library/Sounds`, so it uses
/// "Glass" for a completed turn — the classic alert — instead of a desktop
/// sound theme, which is not a thing there.
#[cfg(target_os = "macos")]
pub const DEFAULT_NOTIFY_SOUNDS: &[&str] = &["/System/Library/Sounds/Glass.aiff"];

/// macOS's counterpart to [`DEFAULT_NOTIFY_SOUNDS`]: "Basso", the classic
/// system error tone.
#[cfg(target_os = "macos")]
pub const DEFAULT_NOTIFY_ERROR_SOUNDS: &[&str] = &["/System/Library/Sounds/Basso.aiff"];

/// Windows uses the wav Windows itself plays for a generic notification
/// (Windows 10 and 11). Older releases ship `notify.wav` alongside it instead,
/// which a config can point `sound-file` at.
#[cfg(windows)]
pub const DEFAULT_NOTIFY_SOUNDS: &[&str] = &[r"C:\Windows\Media\Windows Notify System Generic.wav"];

/// Windows's counterpart to [`DEFAULT_NOTIFY_SOUNDS`]: the "Critical Stop"
/// event sound, which is the system error tone.
#[cfg(windows)]
pub const DEFAULT_NOTIFY_ERROR_SOUNDS: &[&str] = &[r"C:\Windows\Media\Windows Critical Stop.wav"];

/// A platform with no known system sound (neither Unix nor Windows) prefers
/// nothing: the notification is silent until a config names a file.
#[cfg(not(any(unix, windows)))]
pub const DEFAULT_NOTIFY_SOUNDS: &[&str] = &[];

/// See [`DEFAULT_NOTIFY_SOUNDS`] on platforms with no known system sound.
#[cfg(not(any(unix, windows)))]
pub const DEFAULT_NOTIFY_ERROR_SOUNDS: &[&str] = &[];

/// Desktop notifications (`ui.notify`). The TUI shows a desktop notification
/// through the host's notification server and may play an audio file when an
/// agent turn ends, and also when it blocks waiting on the user — a permission
/// ask or a question prompt — so stepping away from the terminal does not stall
/// the turn.
///
/// The toast is on by default and turned off with `disabled #true`. The sound
/// is on by default too and turned off with `sound #false`; `sound-file` and
/// `error-sound-file` only pick the files, they do not turn the sound on, so
/// `sound` alone plays the defaults. Those defaults are per-platform preference
/// lists (see [`DEFAULT_NOTIFY_SOUNDS`]), tried in order until one of them
/// exists; naming a file in the config replaces its list rather than adding to
/// it, and a file that does not exist is silently skipped — so a host without
/// the sound stays quiet rather than failing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyPrefs {
    /// Show the desktop notification when a turn finishes or waits on the user
    /// (the `disabled` toggle, stored inverted in the file: `disabled #true`
    /// turns it off).
    pub toast: bool,
    /// Play a sound when a turn finishes or waits on the user (the `sound`
    /// switch, on by default: `sound #false` turns it off).
    pub sound: bool,
    /// The audio file played when a turn completes or waits on the user
    /// (`sound-file`). `None` keeps the platform's own list
    /// ([`DEFAULT_NOTIFY_SOUNDS`]); setting it pins exactly one file to play
    /// instead.
    pub sound_file: Option<PathBuf>,
    /// The audio file played when a turn fails (`error-sound-file`). `None`
    /// keeps the platform's own list ([`DEFAULT_NOTIFY_ERROR_SOUNDS`]).
    pub error_sound_file: Option<PathBuf>,
}

impl Default for NotifyPrefs {
    fn default() -> Self {
        Self {
            toast: true,
            sound: true,
            sound_file: None,
            error_sound_file: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiPrefs {
    /// Target frames per second for the TUI render loop. `0` disables the cap
    /// (one draw per event, the original behavior). Defaults to 60.
    pub frame_rate: u32,

    /// Default sidebar expansion: `auto` (width-based), `expanded`, or
    /// `collapsed`. `auto` is omitted from the saved file.
    pub sidebar: SidebarPref,

    /// Copy the selection to the system clipboard when a chat drag finalizes.
    /// Off by default; copying stays available via Ctrl+Shift+C.
    pub copy_on_select: bool,

    /// The theme the TUI paints with: `theme "name"` selects a theme defined
    /// by `themes { … }`, a `themes.d` drop-in, or one of the built-ins
    /// (Faerun, Tokyo Night, Kanagawa, Ayu, One, Sha-Chi). `None` keeps the
    /// default: the built-in Faerun theme by the terminal's mode; an unknown
    /// name warns and keeps Faerun.
    pub theme: Option<String>,

    /// How a new session's title is drafted. Defaults to a built-in generated
    /// name; see [`TitleConfig`].
    pub title: TitleConfig,

    /// Attachment-image display prefs for the chat pane.
    pub image: ImagePrefs,

    /// Turn-finished notifications (toast and optional sound); see
    /// [`NotifyPrefs`].
    pub notify: NotifyPrefs,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            frame_rate: 60,
            sidebar: SidebarPref::Auto,
            copy_on_select: false,
            theme: None,
            title: TitleConfig::default(),
            image: ImagePrefs::default(),
            notify: NotifyPrefs::default(),
        }
    }
}

/// How the chat pane renders attached images.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImagePrefs {
    /// The terminal's font cell size in pixels: `cell-size <width>
    /// <height>`. Only the ratio matters (halfblock rows are derived from
    /// it); set it when your terminal's font is far from the 1:2 default
    /// guess, or when the terminal does not report its pixel size.
    pub cell_size: Option<(u16, u16)>,
    /// The graphics protocol images render through: `protocol
    /// halfblocks|kitty|sixel|iterm2`. `halfblocks` (the default) uses
    /// unicode half blocks — plain text cells, safe everywhere. `kitty`
    /// renders through ordinary placeholder cells (scroll-safe for the
    /// chat pane). `sixel` and `iterm2` paint placements that persist at
    /// old screen rows, so the chat pane clamps them to `halfblocks`; the
    /// fullscreen image viewer (the `/images` command) honors any
    /// protocol since nothing scrolls there.
    ///
    /// Omitted (`auto`) the TUI detects the protocol from the terminal
    /// environment: Ghostty and kitty prefer the kitty protocol, iTerm2,
    /// WezTerm, Konsole, foot and Windows Terminal prefer sixel, tmux and
    /// otherwise halfblocks. When a protocol cannot be used the render
    /// descends the priority ladder — kitty → sixel → iterm2 → halfblocks
    /// (the pane: kitty → halfblocks, see [`ImageProtocol`]).
    pub protocol: Option<ImageProtocol>,
}

/// The `[ui.image] protocol` value.
///
/// The render-time priority ladder is `kitty → sixel → iterm2 →
/// halfblocks`: when the configured (or auto-detected) protocol cannot be
/// used the next one down is tried before settling on `halfblocks`. The chat
/// pane only descends kitty → halfblocks (its placement-based alternatives
/// would paint over old rows on scroll); the fullscreen viewer walks the
/// whole ladder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ImageProtocol {
    #[default]
    Halfblocks,
    Sixel,
    Kitty,
    Iterm2,
}

impl ImageProtocol {
    /// Parse the config spelling, case-insensitively.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "halfblocks" => Some(Self::Halfblocks),
            "sixel" => Some(Self::Sixel),
            "kitty" => Some(Self::Kitty),
            "iterm2" => Some(Self::Iterm2),
            _ => None,
        }
    }

    /// Detect the image protocol from the terminal environment — the
    /// auto-detected default when `protocol` is not configured. Env-var
    /// identity mirrors ratatui-image's own terminal map: Terminals that
    /// implement the kitty graphics protocol (kitty itself, Ghostty) are
    /// matched first; sixel-capable families (iTerm2, WezTerm, Konsole,
    /// foot, Windows Terminal) second; tmux and everything else fall back
    /// to halfblocks (tmux swallows raw graphic payloads without its DCS
    /// passthrough, so it always clamps).
    pub fn detect() -> Self {
        Self::detect_in(|name| std::env::var(name).ok())
    }

    /// [`Self::detect`] over an explicit environment, testable.
    pub fn detect_in(env: impl Fn(&str) -> Option<String>) -> Self {
        // The multiplexer clamps first: inner payloads never reach the
        // outer terminal without the DCS passthrough wrapper.
        if env("TMUX").is_some() {
            return Self::Halfblocks;
        }
        let term = env("TERM").unwrap_or_default();
        match env("TERM_PROGRAM").as_deref().map(str::trim) {
            Some("ghostty") => return Self::Kitty,
            Some("iTerm.app") => return Self::Sixel,
            Some("WezTerm") => return Self::Sixel,
            Some("konsole") => return Self::Sixel,
            Some("vscode") => return Self::Halfblocks,
            _ => {}
        }
        if term.starts_with("xterm-kitty") || term.starts_with("xterm-ghostty") {
            return Self::Kitty;
        }
        if term.starts_with("foot") {
            return Self::Sixel;
        }
        if env("KITTY_WINDOW_ID").is_some() || env("KITTY_PID").is_some() {
            return Self::Kitty;
        }
        if [
            "ITERM_SESSION_ID",
            "WEZTERM_EXECUTABLE",
            "KONSOLE_VERSION",
            "WT_SESSION",
        ]
        .iter()
        .any(|key| env(key).is_some())
        {
            return Self::Sixel;
        }
        Self::Halfblocks
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Halfblocks => "halfblocks",
            Self::Sixel => "sixel",
            Self::Kitty => "kitty",
            Self::Iterm2 => "iterm2",
        }
    }

    /// The next protocol down the priority ladder: `kitty → sixel →
    /// iterm2 → halfblocks`. `None` at the bottom — `halfblocks` paints
    /// ordinary text cells and is always constructible.
    pub fn degrade(self) -> Option<Self> {
        match self {
            Self::Kitty => Some(Self::Sixel),
            Self::Sixel => Some(Self::Iterm2),
            Self::Iterm2 => Some(Self::Halfblocks),
            Self::Halfblocks => None,
        }
    }
}

impl std::fmt::Display for ImageProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `attachments { … }` — limits for the composer's attachments and
/// the optional external converter for legacy Office formats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentsConfig {
    /// `max-images` — how many images one user message may carry.
    pub max_images: usize,

    /// `image-budget` — MiB of image payload one streaming request may
    /// carry across the prompt and history (oldest images trim first).
    pub image_budget: usize,

    /// `image-edge` — px the images' long edge is capped to (larger
    /// images are downscaled before sending).
    pub image_edge: u32,

    /// `office-converter` — program (name or path) that converts legacy
    /// `.doc`/`.ppt` files, called with
    /// `--headless --convert-to <docx|pptx> --outdir <dir> <file>` (the
    /// LibreOffice/soffice CLI). Unset, the legacy formats are rejected
    /// with a conversion hint.
    pub office_converter: Option<String>,

    /// `clipboard-command` — program (plus optional quoted arguments) that
    /// prints the clipboard image (png, jpeg, gif, or webp) to standard output,
    /// read by the composer's paste-from-clipboard keybinding. Unset, a platform
    /// helper is auto-detected (`wl-paste`, `xclip`, `pngpaste`, or PowerShell).
    pub clipboard_command: Option<String>,
}

impl Default for AttachmentsConfig {
    fn default() -> Self {
        Self {
            max_images: 8,
            image_budget: 16,
            image_edge: 1568,
            office_converter: None,
            clipboard_command: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentConfig {
    /// `0` = unlimited.
    pub max_turns: usize,

    /// `0` = unlimited.
    pub worker_max_turns: usize,
}

/// Auto-retry for provider connection failures (timeout, reset, HTTP
/// 408/429/5xx). The interval ladder is fixed: 3s, 5s, 10s, 20s, 30s, then
/// 60s for every further attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryConfig {
    /// Maximum auto-retry attempts per connection failure. `0` disables
    /// retrying (a connection failure errors out immediately).
    pub max_retries: usize,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self { max_retries: 10 }
    }
}

impl RetryConfig {
    pub fn effective_max_retries(&self) -> usize {
        self.max_retries
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_turns: default_max_turns(),
            worker_max_turns: 0,
        }
    }
}

impl AgentConfig {
    pub fn effective_max_turns(&self) -> usize {
        effective(self.max_turns)
    }

    pub fn effective_worker_max_turns(&self) -> usize {
        effective(self.worker_max_turns)
    }
}

fn effective(value: usize) -> usize {
    if value == 0 { usize::MAX } else { value }
}

/// Config-file mirror of `shuvarie_lsp::LspConfig`; the `shuvarie-lsp`
/// crate itself stays config-format-free.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LspConfigRepr {
    pub disabled: bool,
    pub servers: BTreeRepr,
}

type BTreeRepr = std::collections::BTreeMap<String, LspServerSpecRepr>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LspServerSpecRepr {
    pub command: Vec<String>,
    pub extensions: Vec<String>,
    pub no_auto_start: bool,
    pub root_markers: Vec<String>,
}

/// `db { … }` — where session data lives: the default per-workspace store
/// (`<WORKSPACE_DIR_NAME>/data.db`) or the shared global one.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DbConfig {
    /// `global-store` — keep sessions in the data dir's shared `data.db`
    /// (one store for every workspace) instead of a per-workspace DB, with
    /// the directory-session map (`session-dir.kdl`) deciding which sessions
    /// belong to which workspace.
    pub global_store: bool,
}

#[cfg(test)]
mod tests;
