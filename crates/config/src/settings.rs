//! The settings catalogue: every scalar, enum, boolean, numeric, and optional
//! text field the `/settings` interface can edit.
//!
//! A [`SettingId`] is the stable identity of one config field; [`SettingId::get`]
//! reads it from a [`Config`], [`SettingId::set`] validates and writes it, and
//! [`SettingId::reset`] restores its default. Because `to_kdl` omits fields at
//! their default, writing the default value back to a layer removes the
//! corresponding node from that file automatically.
//!
//! Structural collections (`permissions`, `tools`, `registries`, `scenes`,
//! `themes`, `decisions`, `ranking`, `default-providers`, `lsp.servers`,
//! `skills.dirs`, `codemode.tools`) are deliberately absent: they have their own
//! dialogs or CLI commands, and cannot be edited as a single row.

use std::path::{Path, PathBuf};

use crate::{CodemodeEnabled, CodemodeMode};
use crate::{Config, ConfigError, ImageProtocol, Result, SidebarPref};

/// Which config layer a `/settings` edit targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsScope {
    /// The global config file (`~/.config/shuvarie/config.kdl`, or the explicit
    /// `--config` file).
    Global,
    /// The workspace's local config file (`./shuvarie.kdl` or
    /// `./.shuvarie/config.kdl`).
    Local,
}

impl SettingsScope {
    /// The word the settings overlay paints on its tab.
    pub fn label(self) -> &'static str {
        match self {
            Self::Global => "Global",
            Self::Local => "Local",
        }
    }
}

/// One staged edit sent to the core: the setting and the value to write, or
/// `None` to reset it to its default (removing the field from the layer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingEdit {
    pub id: SettingId,
    pub value: Option<SettingValue>,
}

/// A snapshot of both config layers and the merged config the core is running
/// under. Sent to the TUI when the settings overlay opens and after every save.
#[derive(Debug, Clone)]
pub struct SettingsSnapshot {
    /// The global layer's own file, parsed on its own (defaults where absent).
    pub global: Config,
    /// The local layer's own file, parsed on its own (defaults where absent).
    pub local: Config,
    /// The merged config the core's turns read.
    pub effective: Config,
    /// The file the Global tab writes.
    pub global_path: PathBuf,
    /// The file the Local tab writes (the first existing workspace candidate,
    /// else `./shuvarie.kdl`).
    pub local_path: PathBuf,
    /// Whether the Local tab may be saved. False when workspace `configs` trust
    /// is denied or an explicit `--config` file replaces the whole chain.
    pub local_writable: bool,
    /// Why the Local tab is read-only, for the overlay to explain.
    pub local_readonly_reason: Option<String>,
    /// Whether the process was started with an explicit `--config` file.
    pub explicit_config: bool,
}

/// How the settings overlay edits a field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    Bool,
    /// A fixed set of string spellings. `allow_unset` adds a leading unset
    /// ("auto") choice used by optional enums such as `ui.image.protocol`.
    Choice {
        choices: &'static [&'static str],
        allow_unset: bool,
    },
    Number {
        min: u64,
        max: u64,
    },
    OptionalNumber {
        min: u64,
        max: u64,
    },
    /// Free text; an empty value clears the field to unset/default.
    OptionalText,
    /// A `width x height` pixel cell size; an empty value clears it.
    CellSize,
}

/// A typed setting value. The variant always matches the setting's
/// [`SettingKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingValue {
    Bool(bool),
    /// `None` is the unset/auto choice; `Some` is one of the kind's choices.
    Choice(Option<String>),
    Number(u64),
    OptionalNumber(Option<u64>),
    /// `None` clears the field.
    OptionalText(Option<String>),
    /// `None` clears the field.
    CellSize(Option<(u16, u16)>),
}

impl SettingValue {
    fn bool(self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(value),
            _ => None,
        }
    }

    fn choice(self) -> Option<Option<String>> {
        match self {
            Self::Choice(value) => Some(value),
            _ => None,
        }
    }

    fn number(self) -> Option<u64> {
        match self {
            Self::Number(value) => Some(value),
            _ => None,
        }
    }

    fn optional_number(self) -> Option<Option<u64>> {
        match self {
            Self::OptionalNumber(value) => Some(value),
            _ => None,
        }
    }

    fn text(self) -> Option<Option<String>> {
        match self {
            Self::OptionalText(value) => Some(value),
            _ => None,
        }
    }

    fn cell_size(self) -> Option<Option<(u16, u16)>> {
        match self {
            Self::CellSize(value) => Some(value),
            _ => None,
        }
    }
}

/// One editable config field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingId {
    UiFrameRate,
    UiSidebar,
    UiCopyOnSelect,
    UiNotifyToast,
    UiNotifySound,
    UiNotifySoundFile,
    UiNotifyErrorSoundFile,
    UiTitleMaxChars,
    UiTitleAutoGen,
    UiTitleProvider,
    UiTitleModel,
    UiTitleSystemPrompt,
    UiImageProtocol,
    UiImageCellSize,
    DbGlobalStore,
    EmbeddingDisabled,
    EmbeddingProvider,
    EmbeddingModel,
    EmbeddingDimensions,
    AgentMaxTurns,
    AgentWorkerMaxTurns,
    AttachmentsMaxImages,
    AttachmentsImageBudget,
    AttachmentsImageEdge,
    AttachmentsOfficeConverter,
    AttachmentsClipboardCommand,
    ContextDisabled,
    ContextReserved,
    ContextKeepRecentTokens,
    ContextToolOutputMaxChars,
    ContextToolOutputMaxBytes,
    ContextPruneToolResults,
    ContextTranscriptDir,
    ContextFallbackContextLength,
    ShellPath,
    RetryMaxRetries,
    SkillsDisabled,
    CodemodeEnabled,
    CodemodeMode,
    CodemodeInlineBudget,
    CodemodeTimeoutMs,
    CodemodeMaxOperations,
    CodemodeMaxToolCalls,
    CodemodeStore,
}

const UNBOUNDED: u64 = u64::MAX;

const SIDEBAR_CHOICES: &[&str] = &["auto", "expanded", "collapsed"];
const IMAGE_PROTOCOL_CHOICES: &[&str] = &["halfblocks", "kitty", "sixel", "iterm2"];
const CODEMODE_ENABLED_CHOICES: &[&str] = &["on", "auto", "off"];
const CODEMODE_MODE_CHOICES: &[&str] = &["declared", "declare-builtin", "only"];

impl SettingId {
    /// Every editable field, in display order (grouped by section).
    pub const ALL: [SettingId; 44] = [
        Self::UiFrameRate,
        Self::UiSidebar,
        Self::UiCopyOnSelect,
        Self::UiNotifyToast,
        Self::UiNotifySound,
        Self::UiNotifySoundFile,
        Self::UiNotifyErrorSoundFile,
        Self::UiTitleMaxChars,
        Self::UiTitleAutoGen,
        Self::UiTitleProvider,
        Self::UiTitleModel,
        Self::UiTitleSystemPrompt,
        Self::UiImageProtocol,
        Self::UiImageCellSize,
        Self::DbGlobalStore,
        Self::EmbeddingDisabled,
        Self::EmbeddingProvider,
        Self::EmbeddingModel,
        Self::EmbeddingDimensions,
        Self::AgentMaxTurns,
        Self::AgentWorkerMaxTurns,
        Self::AttachmentsMaxImages,
        Self::AttachmentsImageBudget,
        Self::AttachmentsImageEdge,
        Self::AttachmentsOfficeConverter,
        Self::AttachmentsClipboardCommand,
        Self::ContextDisabled,
        Self::ContextReserved,
        Self::ContextKeepRecentTokens,
        Self::ContextToolOutputMaxChars,
        Self::ContextToolOutputMaxBytes,
        Self::ContextPruneToolResults,
        Self::ContextTranscriptDir,
        Self::ContextFallbackContextLength,
        Self::ShellPath,
        Self::RetryMaxRetries,
        Self::SkillsDisabled,
        Self::CodemodeEnabled,
        Self::CodemodeMode,
        Self::CodemodeInlineBudget,
        Self::CodemodeTimeoutMs,
        Self::CodemodeMaxOperations,
        Self::CodemodeMaxToolCalls,
        Self::CodemodeStore,
    ];

    /// The group header shown above this setting's section.
    pub fn section(self) -> &'static str {
        match self {
            Self::UiFrameRate
            | Self::UiSidebar
            | Self::UiCopyOnSelect
            | Self::UiImageProtocol
            | Self::UiImageCellSize => "Interface",
            Self::UiNotifyToast
            | Self::UiNotifySound
            | Self::UiNotifySoundFile
            | Self::UiNotifyErrorSoundFile => "Notifications",
            Self::UiTitleMaxChars
            | Self::UiTitleAutoGen
            | Self::UiTitleProvider
            | Self::UiTitleModel
            | Self::UiTitleSystemPrompt => "Title",
            Self::DbGlobalStore => "Database",
            Self::EmbeddingDisabled
            | Self::EmbeddingProvider
            | Self::EmbeddingModel
            | Self::EmbeddingDimensions => "Embeddings",
            Self::AgentMaxTurns | Self::AgentWorkerMaxTurns => "Agent",
            Self::AttachmentsMaxImages
            | Self::AttachmentsImageBudget
            | Self::AttachmentsImageEdge
            | Self::AttachmentsOfficeConverter
            | Self::AttachmentsClipboardCommand => "Attachments",
            Self::ContextDisabled
            | Self::ContextReserved
            | Self::ContextKeepRecentTokens
            | Self::ContextToolOutputMaxChars
            | Self::ContextToolOutputMaxBytes
            | Self::ContextPruneToolResults
            | Self::ContextTranscriptDir
            | Self::ContextFallbackContextLength => "Context",
            Self::ShellPath => "Shell",
            Self::RetryMaxRetries => "Retry",
            Self::SkillsDisabled => "Skills",
            Self::CodemodeEnabled
            | Self::CodemodeMode
            | Self::CodemodeInlineBudget
            | Self::CodemodeTimeoutMs
            | Self::CodemodeMaxOperations
            | Self::CodemodeMaxToolCalls
            | Self::CodemodeStore => "Codemode",
        }
    }

    /// The short row label.
    pub fn label(self) -> &'static str {
        match self {
            Self::UiFrameRate => "Frame rate",
            Self::UiSidebar => "Sidebar",
            Self::UiCopyOnSelect => "Copy on select",
            Self::UiNotifyToast => "Desktop toast",
            Self::UiNotifySound => "Notification sound",
            Self::UiNotifySoundFile => "Sound file",
            Self::UiNotifyErrorSoundFile => "Error sound file",
            Self::UiTitleMaxChars => "Title max chars",
            Self::UiTitleAutoGen => "Auto-generate title",
            Self::UiTitleProvider => "Title provider",
            Self::UiTitleModel => "Title model",
            Self::UiTitleSystemPrompt => "Title prompt",
            Self::UiImageProtocol => "Image protocol",
            Self::UiImageCellSize => "Image cell size",
            Self::DbGlobalStore => "Global store",
            Self::EmbeddingDisabled => "Embeddings off",
            Self::EmbeddingProvider => "Embedding provider",
            Self::EmbeddingModel => "Embedding model",
            Self::EmbeddingDimensions => "Embedding dimensions",
            Self::AgentMaxTurns => "Max turns",
            Self::AgentWorkerMaxTurns => "Worker max turns",
            Self::AttachmentsMaxImages => "Max images",
            Self::AttachmentsImageBudget => "Image budget (MiB)",
            Self::AttachmentsImageEdge => "Image edge (px)",
            Self::AttachmentsOfficeConverter => "Office converter",
            Self::AttachmentsClipboardCommand => "Clipboard command",
            Self::ContextDisabled => "Context management off",
            Self::ContextReserved => "Reserved tokens",
            Self::ContextKeepRecentTokens => "Keep recent tokens",
            Self::ContextToolOutputMaxChars => "Tool output max chars",
            Self::ContextToolOutputMaxBytes => "Tool output max bytes",
            Self::ContextPruneToolResults => "Prune tool results",
            Self::ContextTranscriptDir => "Transcript dir",
            Self::ContextFallbackContextLength => "Fallback context length",
            Self::ShellPath => "Shell path",
            Self::RetryMaxRetries => "Max retries",
            Self::SkillsDisabled => "Skills off",
            Self::CodemodeEnabled => "Codemode offered",
            Self::CodemodeMode => "Codemode mode",
            Self::CodemodeInlineBudget => "Inline budget",
            Self::CodemodeTimeoutMs => "Timeout (ms)",
            Self::CodemodeMaxOperations => "Operation limit",
            Self::CodemodeMaxToolCalls => "Tool calls per script",
            Self::CodemodeStore => "Keep script state",
        }
    }

    /// The sentence the overlay shows for the highlighted row.
    pub fn description(self) -> &'static str {
        match self {
            Self::UiFrameRate => "Target frames per second for the TUI; 0 removes the cap.",
            Self::UiSidebar => "Default sidebar expansion: auto, expanded, or collapsed.",
            Self::UiCopyOnSelect => "Copy a chat selection to the clipboard when the drag ends.",
            Self::UiNotifyToast => "Show a desktop notification when a turn finishes or waits.",
            Self::UiNotifySound => "Play a sound when a turn finishes, fails, or waits.",
            Self::UiNotifySoundFile => "Pin one audio file for finished and waiting turns.",
            Self::UiNotifyErrorSoundFile => "Pin one audio file for failed turns.",
            Self::UiTitleMaxChars => "Cap on the characters of a generated session title.",
            Self::UiTitleAutoGen => "Draft a new session's title with an LLM on the first prompt.",
            Self::UiTitleProvider => "Provider connection the title call runs on.",
            Self::UiTitleModel => "Model id the title call runs on.",
            Self::UiTitleSystemPrompt => "System prompt for the title call.",
            Self::UiImageProtocol => {
                "Graphics protocol for images; auto detects it from the terminal."
            }
            Self::UiImageCellSize => {
                "Terminal font cell size in pixels, width x height; auto derives it."
            }
            Self::DbGlobalStore => "Share one session store across every workspace.",
            Self::EmbeddingDisabled => "Turn semantic search embeddings off.",
            Self::EmbeddingProvider => "Provider connection used for embeddings.",
            Self::EmbeddingModel => "Embedding model id.",
            Self::EmbeddingDimensions => "Embedding vector dimensions.",
            Self::AgentMaxTurns => "Maximum turns per request; 0 is unlimited.",
            Self::AgentWorkerMaxTurns => "Maximum turns for a subagent worker; 0 is unlimited.",
            Self::AttachmentsMaxImages => "How many images one user message may carry.",
            Self::AttachmentsImageBudget => "MiB of image payload one streaming request may carry.",
            Self::AttachmentsImageEdge => "Longest edge in pixels that images are downscaled to.",
            Self::AttachmentsOfficeConverter => {
                "Program that converts legacy .doc/.ppt files (e.g. soffice)."
            }
            Self::AttachmentsClipboardCommand => {
                "Program that prints the clipboard image to standard output."
            }
            Self::ContextDisabled => "Turn context trimming and compaction off.",
            Self::ContextReserved => {
                "Tokens reserved for the reply and safety buffer; 0 derives it."
            }
            Self::ContextKeepRecentTokens => {
                "Tokens kept verbatim as the recent tail; 0 derives it."
            }
            Self::ContextToolOutputMaxChars => {
                "Maximum characters of a tool result sent to the model; 0 disables."
            }
            Self::ContextToolOutputMaxBytes => {
                "Maximum bytes of a tool result sent to the model; 0 disables."
            }
            Self::ContextPruneToolResults => {
                "Replace stale tool results with a one-line skeleton in requests."
            }
            Self::ContextTranscriptDir => "Directory compaction spills old transcript regions to.",
            Self::ContextFallbackContextLength => {
                "Context length assumed when the catalog knows no window for the model."
            }
            Self::ShellPath => "Shell executable `run_shell` runs commands through.",
            Self::RetryMaxRetries => "Auto-retry attempts per connection failure; 0 disables.",
            Self::SkillsDisabled => "Do not load or offer skills.",
            Self::CodemodeEnabled => "Whether the scripting tool is offered: on, auto, or off.",
            Self::CodemodeMode => "How tools stay in the model's roster: declared, builtins, only.",
            Self::CodemodeInlineBudget => "Estimated tokens of inlined tool declarations.",
            Self::CodemodeTimeoutMs => "Wall-clock budget for one script in ms; 0 is none.",
            Self::CodemodeMaxOperations => "Rhai operations per script; 0 is unlimited.",
            Self::CodemodeMaxToolCalls => "Nested tool calls per script; 0 is unlimited.",
            Self::CodemodeStore => {
                "Expose `store`/`load` so script state survives between scripts."
            }
        }
    }

    /// A note for fields that do not apply live, shown beside the description.
    pub fn restart_note(self) -> Option<&'static str> {
        match self {
            Self::UiFrameRate => Some("takes effect on restart"),
            Self::DbGlobalStore => Some("the store path is chosen at startup"),
            Self::EmbeddingDisabled
            | Self::EmbeddingProvider
            | Self::EmbeddingModel
            | Self::EmbeddingDimensions => Some("embeddings are wired at startup"),
            Self::ShellPath => Some("the shell is resolved at startup"),
            Self::SkillsDisabled => Some("run /reload or restart to re-discover skills"),
            _ => None,
        }
    }

    pub fn kind(self) -> SettingKind {
        match self {
            Self::UiFrameRate => SettingKind::Number {
                min: 0,
                max: u64::from(u32::MAX),
            },
            Self::UiSidebar => SettingKind::Choice {
                choices: SIDEBAR_CHOICES,
                allow_unset: false,
            },
            Self::UiImageProtocol => SettingKind::Choice {
                choices: IMAGE_PROTOCOL_CHOICES,
                allow_unset: true,
            },
            Self::CodemodeEnabled => SettingKind::Choice {
                choices: CODEMODE_ENABLED_CHOICES,
                allow_unset: false,
            },
            Self::CodemodeMode => SettingKind::Choice {
                choices: CODEMODE_MODE_CHOICES,
                allow_unset: false,
            },
            Self::UiTitleMaxChars => SettingKind::Number {
                min: 1,
                max: UNBOUNDED,
            },
            Self::EmbeddingDimensions => SettingKind::OptionalNumber {
                min: 1,
                max: u64::from(u32::MAX),
            },
            Self::AttachmentsMaxImages => SettingKind::Number { min: 1, max: 128 },
            Self::AttachmentsImageBudget => SettingKind::Number { min: 1, max: 4096 },
            Self::AttachmentsImageEdge => SettingKind::Number { min: 32, max: 8000 },
            Self::UiImageCellSize => SettingKind::CellSize,
            Self::UiNotifySoundFile
            | Self::UiNotifyErrorSoundFile
            | Self::UiTitleProvider
            | Self::UiTitleModel
            | Self::UiTitleSystemPrompt
            | Self::EmbeddingProvider
            | Self::EmbeddingModel
            | Self::AttachmentsOfficeConverter
            | Self::AttachmentsClipboardCommand
            | Self::ContextTranscriptDir
            | Self::ShellPath => SettingKind::OptionalText,
            Self::UiNotifyToast
            | Self::UiNotifySound
            | Self::UiCopyOnSelect
            | Self::UiTitleAutoGen
            | Self::DbGlobalStore
            | Self::EmbeddingDisabled
            | Self::ContextDisabled
            | Self::ContextPruneToolResults
            | Self::SkillsDisabled
            | Self::CodemodeStore => SettingKind::Bool,
            _ => SettingKind::Number {
                min: 0,
                max: UNBOUNDED,
            },
        }
    }

    /// Reads the field from `config`.
    pub fn get(self, config: &Config) -> SettingValue {
        match self {
            Self::UiFrameRate => SettingValue::Number(u64::from(config.ui.frame_rate)),
            Self::UiSidebar => SettingValue::Choice(Some(
                match config.ui.sidebar {
                    SidebarPref::Auto => "auto",
                    SidebarPref::Expanded => "expanded",
                    SidebarPref::Collapsed => "collapsed",
                }
                .to_string(),
            )),
            Self::UiCopyOnSelect => SettingValue::Bool(config.ui.copy_on_select),
            Self::UiNotifyToast => SettingValue::Bool(config.ui.notify.toast),
            Self::UiNotifySound => SettingValue::Bool(config.ui.notify.sound),
            Self::UiNotifySoundFile => SettingValue::OptionalText(
                config
                    .ui
                    .notify
                    .sound_file
                    .as_ref()
                    .map(|path| path.display().to_string()),
            ),
            Self::UiNotifyErrorSoundFile => SettingValue::OptionalText(
                config
                    .ui
                    .notify
                    .error_sound_file
                    .as_ref()
                    .map(|path| path.display().to_string()),
            ),
            Self::UiTitleMaxChars => SettingValue::Number(config.ui.title.max_chars as u64),
            Self::UiTitleAutoGen => SettingValue::Bool(config.ui.title.auto_gen),
            Self::UiTitleProvider => SettingValue::OptionalText(config.ui.title.provider.clone()),
            Self::UiTitleModel => SettingValue::OptionalText(config.ui.title.model.clone()),
            Self::UiTitleSystemPrompt => {
                SettingValue::OptionalText(config.ui.title.system_prompt.clone())
            }
            Self::UiImageProtocol => SettingValue::Choice(
                config
                    .ui
                    .image
                    .protocol
                    .map(|protocol| protocol.as_str().to_string()),
            ),
            Self::UiImageCellSize => SettingValue::CellSize(config.ui.image.cell_size),
            Self::DbGlobalStore => SettingValue::Bool(config.db.global_store),
            Self::EmbeddingDisabled => SettingValue::Bool(config.embedding.disabled),
            Self::EmbeddingProvider => {
                SettingValue::OptionalText(config.embedding.provider.clone())
            }
            Self::EmbeddingModel => SettingValue::OptionalText(config.embedding.model.clone()),
            Self::EmbeddingDimensions => {
                SettingValue::OptionalNumber(config.embedding.dimensions.map(u64::from))
            }
            Self::AgentMaxTurns => SettingValue::Number(config.agent.max_turns as u64),
            Self::AgentWorkerMaxTurns => SettingValue::Number(config.agent.worker_max_turns as u64),
            Self::AttachmentsMaxImages => {
                SettingValue::Number(config.attachments.max_images as u64)
            }
            Self::AttachmentsImageBudget => {
                SettingValue::Number(config.attachments.image_budget as u64)
            }
            Self::AttachmentsImageEdge => {
                SettingValue::Number(u64::from(config.attachments.image_edge))
            }
            Self::AttachmentsOfficeConverter => {
                SettingValue::OptionalText(config.attachments.office_converter.clone())
            }
            Self::AttachmentsClipboardCommand => {
                SettingValue::OptionalText(config.attachments.clipboard_command.clone())
            }
            Self::ContextDisabled => SettingValue::Bool(config.context.disabled),
            Self::ContextReserved => SettingValue::Number(config.context.reserved),
            Self::ContextKeepRecentTokens => {
                SettingValue::Number(config.context.keep_recent_tokens)
            }
            Self::ContextToolOutputMaxChars => {
                SettingValue::Number(config.context.tool_output_max_chars as u64)
            }
            Self::ContextToolOutputMaxBytes => {
                SettingValue::Number(config.context.tool_output_max_bytes as u64)
            }
            Self::ContextPruneToolResults => SettingValue::Bool(config.context.prune_tool_results),
            Self::ContextTranscriptDir => {
                SettingValue::OptionalText(config.context.transcript_dir.clone())
            }
            Self::ContextFallbackContextLength => {
                SettingValue::Number(config.context.fallback_context_length)
            }
            Self::ShellPath => SettingValue::OptionalText(config.shell.path.clone()),
            Self::RetryMaxRetries => SettingValue::Number(config.retry.max_retries as u64),
            Self::SkillsDisabled => SettingValue::Bool(config.skills.disabled),
            Self::CodemodeEnabled => SettingValue::Choice(Some(
                match config.codemode.enabled {
                    CodemodeEnabled::On => "on",
                    CodemodeEnabled::Auto => "auto",
                    CodemodeEnabled::Off => "off",
                }
                .to_string(),
            )),
            Self::CodemodeMode => {
                SettingValue::Choice(Some(config.codemode.mode.as_str().to_string()))
            }
            Self::CodemodeInlineBudget => {
                SettingValue::Number(config.codemode.inline_budget as u64)
            }
            Self::CodemodeTimeoutMs => SettingValue::Number(config.codemode.timeout_ms),
            Self::CodemodeMaxOperations => SettingValue::Number(config.codemode.max_operations),
            Self::CodemodeMaxToolCalls => {
                SettingValue::Number(config.codemode.max_tool_calls as u64)
            }
            Self::CodemodeStore => SettingValue::Bool(config.codemode.store),
        }
    }

    /// The value a freshly created [`Config`] gives the field.
    pub fn default_value(self) -> SettingValue {
        self.get(&Config::default())
    }

    /// Whether `config` holds the field's default value (and so writes no node).
    pub fn is_default(self, config: &Config) -> bool {
        self.get(config) == self.default_value()
    }

    /// Validates and writes `value` into `config`.
    pub fn set(self, config: &mut Config, value: &SettingValue) -> Result<()> {
        self.validate(value)?;
        match self {
            Self::UiFrameRate => {
                config.ui.frame_rate = to_u32(value.clone().number().unwrap_or_default())?;
            }
            Self::UiSidebar => {
                let choice = value
                    .clone()
                    .choice()
                    .flatten()
                    .unwrap_or_else(|| "auto".to_string());
                config.ui.sidebar = match choice.as_str() {
                    "auto" => SidebarPref::Auto,
                    "expanded" => SidebarPref::Expanded,
                    "collapsed" => SidebarPref::Collapsed,
                    other => return Err(setting_error(format!("unknown sidebar `{other}`"))),
                };
            }
            Self::UiCopyOnSelect => {
                config.ui.copy_on_select = value.clone().bool().unwrap_or_default();
            }
            Self::UiNotifyToast => {
                config.ui.notify.toast = value.clone().bool().unwrap_or_default();
            }
            Self::UiNotifySound => {
                config.ui.notify.sound = value.clone().bool().unwrap_or_default();
            }
            Self::UiNotifySoundFile => {
                config.ui.notify.sound_file = optional_path(value.clone().text().unwrap_or(None))?;
            }
            Self::UiNotifyErrorSoundFile => {
                config.ui.notify.error_sound_file =
                    optional_path(value.clone().text().unwrap_or(None))?;
            }
            Self::UiTitleMaxChars => {
                config.ui.title.max_chars = to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::UiTitleAutoGen => {
                config.ui.title.auto_gen = value.clone().bool().unwrap_or_default();
            }
            Self::UiTitleProvider => {
                config.ui.title.provider = optional_string(value.clone().text().unwrap_or(None))?;
            }
            Self::UiTitleModel => {
                config.ui.title.model = optional_string(value.clone().text().unwrap_or(None))?;
            }
            Self::UiTitleSystemPrompt => {
                config.ui.title.system_prompt =
                    optional_prompt(value.clone().text().unwrap_or(None))?;
            }
            Self::UiImageProtocol => {
                let choice = value.clone().choice().unwrap_or(None);
                config.ui.image.protocol = match choice {
                    None => None,
                    Some(name) => Some(ImageProtocol::parse(&name).ok_or_else(|| {
                        setting_error(format!("unknown image protocol `{name}`"))
                    })?),
                };
            }
            Self::UiImageCellSize => {
                config.ui.image.cell_size = value.clone().cell_size().unwrap_or(None);
            }
            Self::DbGlobalStore => {
                config.db.global_store = value.clone().bool().unwrap_or_default();
            }
            Self::EmbeddingDisabled => {
                config.embedding.disabled = value.clone().bool().unwrap_or_default();
            }
            Self::EmbeddingProvider => {
                config.embedding.provider = optional_string(value.clone().text().unwrap_or(None))?;
            }
            Self::EmbeddingModel => {
                config.embedding.model = optional_string(value.clone().text().unwrap_or(None))?;
            }
            Self::EmbeddingDimensions => {
                config.embedding.dimensions = match value.clone().optional_number().unwrap_or(None)
                {
                    None => None,
                    Some(n) => Some(to_u32(n)?),
                };
            }
            Self::AgentMaxTurns => {
                config.agent.max_turns = to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::AgentWorkerMaxTurns => {
                config.agent.worker_max_turns =
                    to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::AttachmentsMaxImages => {
                config.attachments.max_images =
                    to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::AttachmentsImageBudget => {
                config.attachments.image_budget =
                    to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::AttachmentsImageEdge => {
                config.attachments.image_edge = to_u32(value.clone().number().unwrap_or_default())?;
            }
            Self::AttachmentsOfficeConverter => {
                config.attachments.office_converter =
                    optional_string(value.clone().text().unwrap_or(None))?;
            }
            Self::AttachmentsClipboardCommand => {
                config.attachments.clipboard_command =
                    optional_string(value.clone().text().unwrap_or(None))?;
            }
            Self::ContextDisabled => {
                config.context.disabled = value.clone().bool().unwrap_or_default();
            }
            Self::ContextReserved => {
                config.context.reserved = value.clone().number().unwrap_or_default();
            }
            Self::ContextKeepRecentTokens => {
                config.context.keep_recent_tokens = value.clone().number().unwrap_or_default();
            }
            Self::ContextToolOutputMaxChars => {
                config.context.tool_output_max_chars =
                    to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::ContextToolOutputMaxBytes => {
                config.context.tool_output_max_bytes =
                    to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::ContextPruneToolResults => {
                config.context.prune_tool_results = value.clone().bool().unwrap_or_default();
            }
            Self::ContextTranscriptDir => {
                config.context.transcript_dir =
                    optional_string(value.clone().text().unwrap_or(None))?;
            }
            Self::ContextFallbackContextLength => {
                config.context.fallback_context_length = value.clone().number().unwrap_or_default();
            }
            Self::ShellPath => {
                config.shell.path = optional_string(value.clone().text().unwrap_or(None))?;
            }
            Self::RetryMaxRetries => {
                config.retry.max_retries = to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::SkillsDisabled => {
                config.skills.disabled = value.clone().bool().unwrap_or_default();
            }
            Self::CodemodeEnabled => {
                let choice = value
                    .clone()
                    .choice()
                    .flatten()
                    .unwrap_or_else(|| "on".to_string());
                config.codemode.enabled = match choice.as_str() {
                    "on" => CodemodeEnabled::On,
                    "auto" => CodemodeEnabled::Auto,
                    "off" => CodemodeEnabled::Off,
                    other => {
                        return Err(setting_error(format!("unknown codemode state `{other}`")));
                    }
                };
            }
            Self::CodemodeMode => {
                let choice = value
                    .clone()
                    .choice()
                    .flatten()
                    .unwrap_or_else(|| "declare-builtin".to_string());
                config.codemode.mode = match choice.as_str() {
                    "declared" => CodemodeMode::Declared,
                    "declare-builtin" => CodemodeMode::DeclareBuiltin,
                    "only" => CodemodeMode::Only,
                    other => return Err(setting_error(format!("unknown codemode mode `{other}`"))),
                };
            }
            Self::CodemodeInlineBudget => {
                config.codemode.inline_budget =
                    to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::CodemodeTimeoutMs => {
                config.codemode.timeout_ms = value.clone().number().unwrap_or_default();
            }
            Self::CodemodeMaxOperations => {
                config.codemode.max_operations = value.clone().number().unwrap_or_default();
            }
            Self::CodemodeMaxToolCalls => {
                config.codemode.max_tool_calls =
                    to_usize(value.clone().number().unwrap_or_default())?;
            }
            Self::CodemodeStore => {
                config.codemode.store = value.clone().bool().unwrap_or_default();
            }
        }
        Ok(())
    }

    /// Restores the setting to its default (which removes it from a saved
    /// layer).
    pub fn reset(self, config: &mut Config) {
        let default = self.default_value();
        let _ = self.set(config, &default);
    }

    /// Checks the value's shape and range against the setting's kind.
    fn validate(self, value: &SettingValue) -> Result<()> {
        let name = self.label();
        match self.kind() {
            SettingKind::Bool => {
                if value.clone().bool().is_none() {
                    return Err(setting_error(format!("`{name}` expects on or off")));
                }
            }
            SettingKind::Choice {
                choices,
                allow_unset,
            } => {
                let Some(choice) = value.clone().choice() else {
                    return Err(setting_error(format!("`{name}` expects a choice")));
                };
                match choice {
                    None if allow_unset => {}
                    None => return Err(setting_error(format!("`{name}` needs a value"))),
                    Some(choice) if choices.contains(&choice.as_str()) => {}
                    Some(choice) => {
                        return Err(setting_error(format!(
                            "`{name}` does not accept `{choice}` (expected {})",
                            choices.join(", ")
                        )));
                    }
                }
            }
            SettingKind::Number { min, max } => {
                let Some(number) = value.clone().number() else {
                    return Err(setting_error(format!("`{name}` expects a number")));
                };
                check_range(name, number, min, max)?;
            }
            SettingKind::OptionalNumber { min, max } => {
                let Some(number) = value.clone().optional_number() else {
                    return Err(setting_error(format!("`{name}` expects a number")));
                };
                if let Some(number) = number {
                    check_range(name, number, min, max)?;
                }
            }
            SettingKind::OptionalText => {
                if value.clone().text().is_none() {
                    return Err(setting_error(format!("`{name}` expects text")));
                }
            }
            SettingKind::CellSize => match value.clone().cell_size() {
                Some(None) => {}
                Some(Some((width, height))) if width > 0 && height > 0 => {}
                Some(Some(_)) => {
                    return Err(setting_error(format!("`{name}` must be greater than zero")));
                }
                None => return Err(setting_error(format!("`{name}` expects a pixel size"))),
            },
        }
        // Range checks for fields that do not fit the final catch-all arm.
        if let SettingValue::Number(number) = value {
            match self {
                Self::UiFrameRate => check_range(name, *number, 0, u64::from(u32::MAX))?,
                Self::UiTitleMaxChars => check_range(name, *number, 1, UNBOUNDED)?,
                Self::AttachmentsMaxImages => check_range(name, *number, 1, 128)?,
                Self::AttachmentsImageBudget => check_range(name, *number, 1, 4096)?,
                Self::AttachmentsImageEdge => check_range(name, *number, 32, 8000)?,
                _ => {}
            }
        }
        Ok(())
    }
}

fn check_range(name: &str, value: u64, min: u64, max: u64) -> Result<()> {
    if value < min || value > max {
        let range = if max == UNBOUNDED {
            format!("at least {min}")
        } else {
            format!("{min}..={max}")
        };
        return Err(setting_error(format!(
            "`{name}` must be {range} (got {value})"
        )));
    }
    Ok(())
}

fn setting_error(message: impl Into<String>) -> ConfigError {
    ConfigError::Setting(message.into())
}

fn to_u32(value: u64) -> Result<u32> {
    u32::try_from(value).map_err(|_| setting_error(format!("{value} does not fit in 32 bits")))
}

fn to_usize(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| setting_error(format!("{value} does not fit in memory")))
}

/// An optional text field: blank clears it, surrounding whitespace is trimmed.
fn optional_string(value: Option<String>) -> Result<Option<String>> {
    match value {
        None => Ok(None),
        Some(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

/// The prompt fields reject blank values at parse time, so blank clears them.
fn optional_prompt(value: Option<String>) -> Result<Option<String>> {
    match value {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Ok(None),
        Some(text) => Ok(Some(text)),
    }
}

/// The notification sound files reject blank paths at parse time, so blank
/// clears them.
fn optional_path(value: Option<String>) -> Result<Option<PathBuf>> {
    match value {
        None => Ok(None),
        Some(path) if path.trim().is_empty() => Ok(None),
        Some(path) => Ok(Some(PathBuf::from(path))),
    }
}

impl Config {
    /// The workspace config file `/settings`'s Local tab writes: the first
    /// existing local candidate (`./shuvarie.kdl`, then
    /// `./.shuvarie/config.kdl`), else `./shuvarie.kdl` to create.
    pub fn local_config_path(cwd: &Path) -> PathBuf {
        let candidates = Self::local_config_candidates(cwd);
        candidates
            .iter()
            .find(|path| path.exists())
            .cloned()
            .unwrap_or_else(|| candidates[0].clone())
    }

    /// The file `/settings`'s Global tab writes: the explicit `--config` file
    /// when one was given, else the platform's global config path.
    pub fn global_config_path(explicit: Option<&Path>) -> Result<PathBuf> {
        match explicit {
            Some(path) => Ok(path.to_path_buf()),
            None => Self::config_path(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value that is guaranteed to differ from the setting's default.
    fn non_default(id: SettingId) -> SettingValue {
        let default = id.default_value();
        match id.kind() {
            SettingKind::Bool => SettingValue::Bool(default.bool() == Some(false)),
            SettingKind::Choice {
                choices,
                allow_unset,
            } => match default.choice().flatten() {
                Some(current) => {
                    let index = choices
                        .iter()
                        .position(|choice| *choice == current)
                        .unwrap_or(0);
                    SettingValue::Choice(Some(choices[(index + 1) % choices.len()].to_string()))
                }
                None if allow_unset => SettingValue::Choice(Some(choices[0].to_string())),
                None => SettingValue::Choice(Some(choices[0].to_string())),
            },
            SettingKind::Number { min, max } => {
                let current = default.number().unwrap_or(0);
                let next = if current < max {
                    current + 1
                } else {
                    current - 1
                };
                let next = next.max(min);
                SettingValue::Number(if next == current { current + 1 } else { next })
            }
            SettingKind::OptionalNumber { min, .. } => match default.optional_number().flatten() {
                Some(current) => SettingValue::OptionalNumber(Some(if current + 1 >= min {
                    current + 1
                } else {
                    min
                })),
                None => SettingValue::OptionalNumber(Some(min)),
            },
            SettingKind::OptionalText => match default.text().flatten() {
                Some(_) => SettingValue::OptionalText(None),
                None => SettingValue::OptionalText(Some("changed".to_string())),
            },
            SettingKind::CellSize => SettingValue::CellSize(Some((10, 20))),
        }
    }

    #[test]
    fn every_setting_round_trips_through_kdl() {
        for id in SettingId::ALL {
            let mut config = Config::default();
            let value = non_default(id);
            assert_ne!(
                value,
                id.default_value(),
                "{id:?}: the test value must differ from the default"
            );
            id.set(&mut config, &value)
                .unwrap_or_else(|e| panic!("{id:?}: {e}"));
            assert_eq!(id.get(&config), value, "{id:?} reads back its value");
            assert!(!id.is_default(&config), "{id:?} is no longer default");

            let text = crate::config_kdl::to_kdl(&config).unwrap();
            assert!(
                !text.trim().is_empty(),
                "{id:?}: non-default config must write something"
            );
            let parsed = crate::config_kdl::from_kdl(&text)
                .unwrap_or_else(|e| panic!("{id:?} writes unparsable KDL: {e}\n{text}"));
            assert_eq!(id.get(&parsed), value, "{id:?} survives a KDL round trip");
        }
    }

    #[test]
    fn resetting_every_setting_removes_the_nodes_from_kdl() {
        let mut config = Config::default();
        for id in SettingId::ALL {
            id.set(&mut config, &non_default(id)).unwrap();
        }
        assert!(
            !crate::config_kdl::to_kdl(&config)
                .unwrap()
                .trim()
                .is_empty(),
            "the populated config has nodes to remove"
        );
        for id in SettingId::ALL {
            id.reset(&mut config);
            assert_eq!(
                id.get(&config),
                id.default_value(),
                "{id:?} resets to its default"
            );
            assert!(id.is_default(&config), "{id:?} is default after reset");
        }
        assert_eq!(config, Config::default());
        let text = crate::config_kdl::to_kdl(&config).unwrap();
        assert!(
            text.trim().is_empty(),
            "defaults write no nodes at all: {text:?}"
        );
    }

    #[test]
    fn setting_a_value_to_its_default_removes_the_field() {
        let mut config = Config::default();
        SettingId::UiFrameRate
            .set(&mut config, &SettingValue::Number(30))
            .unwrap();
        let text = crate::config_kdl::to_kdl(&config).unwrap();
        assert!(text.contains("frame-rate 30"), "{text}");

        SettingId::UiFrameRate
            .set(&mut config, &SettingValue::Number(60))
            .unwrap();
        let text = crate::config_kdl::to_kdl(&config).unwrap();
        assert!(
            !text.contains("ui") && !text.contains("frame-rate"),
            "the ui section disappears with its last field: {text:?}"
        );
    }

    #[test]
    fn invalid_values_are_rejected_before_they_reach_the_file() {
        let mut config = Config::default();
        for (id, value) in [
            (SettingId::AttachmentsMaxImages, SettingValue::Number(0)),
            (SettingId::AttachmentsMaxImages, SettingValue::Number(129)),
            (SettingId::AttachmentsImageEdge, SettingValue::Number(31)),
            (SettingId::UiTitleMaxChars, SettingValue::Number(0)),
            (
                SettingId::UiSidebar,
                SettingValue::Choice(Some("diagonal".to_string())),
            ),
            (
                SettingId::UiImageProtocol,
                SettingValue::Choice(Some("bmp".to_string())),
            ),
            (SettingId::CodemodeMode, SettingValue::Choice(None)),
        ] {
            let err = id.set(&mut config, &value).unwrap_err();
            assert!(
                matches!(err, ConfigError::Setting(_)),
                "{id:?} with {value:?} must be rejected, got {err:?}"
            );
        }
        assert_eq!(config, Config::default(), "rejected values change nothing");
    }

    #[test]
    fn optional_text_clears_to_unset_and_never_writes_a_blank_node() {
        let mut config = Config::default();
        SettingId::ShellPath
            .set(
                &mut config,
                &SettingValue::OptionalText(Some("  /bin/zsh  ".to_string())),
            )
            .unwrap();
        assert_eq!(config.shell.path.as_deref(), Some("/bin/zsh"));

        SettingId::ShellPath
            .set(
                &mut config,
                &SettingValue::OptionalText(Some("   ".to_string())),
            )
            .unwrap();
        assert_eq!(config.shell.path, None);
        assert_eq!(config, Config::default());
    }

    #[test]
    fn image_protocol_auto_is_the_unset_choice() {
        let id = SettingId::UiImageProtocol;
        assert_eq!(id.default_value(), SettingValue::Choice(None));

        let mut config = Config::default();
        id.set(
            &mut config,
            &SettingValue::Choice(Some("kitty".to_string())),
        )
        .unwrap();
        assert_eq!(config.ui.image.protocol, Some(ImageProtocol::Kitty));
        let text = crate::config_kdl::to_kdl(&config).unwrap();
        assert!(
            text.contains("protocol") && text.contains("kitty"),
            "{text}"
        );

        id.set(&mut config, &SettingValue::Choice(None)).unwrap();
        assert_eq!(config.ui.image.protocol, None);
        assert_eq!(config, Config::default());
    }

    #[test]
    fn local_config_path_prefers_the_first_existing_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join(crate::LOCAL_CONFIG_FILE_NAME);
        let nested = dir
            .path()
            .join(crate::WORKSPACE_DIR_NAME)
            .join("config.kdl");
        assert_eq!(
            Config::local_config_path(dir.path()),
            top,
            "with nothing on disk the workspace-root file is created"
        );

        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, "").unwrap();
        assert_eq!(
            Config::local_config_path(dir.path()),
            nested,
            "an existing nested config is edited rather than shadowed"
        );

        std::fs::write(&top, "").unwrap();
        assert_eq!(
            Config::local_config_path(dir.path()),
            top,
            "the workspace-root file outranks the nested one"
        );
    }
}
