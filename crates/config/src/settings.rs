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

/// Declares the settings catalogue: the [`SettingId`] enum with its display
/// order, plus every field's metadata, kind, reader and writer in one table.
/// An entry's `get` closure reads the field from a `&Config` and returns a
/// [`SettingValue`]; its `set` closure validates nothing itself (the macro
/// runs [`SettingId::validate`] first) and applies a `&SettingValue` to a
/// `&mut Config`.
macro_rules! settings_catalogue {
    (
        $(
            $variant:ident => {
                section: $section:literal,
                label: $label:literal,
                description: $description:literal,
                $( restart: $restart:literal, )?
                kind: $kind:expr,
                get: $get:expr,
                set: $set:expr,
            }
        ),* $(,)?
    ) => {
        /// One editable config field.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum SettingId {
            $( $variant, )*
        }

        impl SettingId {
            /// Every editable field, in display order (grouped by section).
            pub const ALL: [SettingId; settings_catalogue!(@count $($variant),*)] =
                [$( Self::$variant, )*];

            /// The group header shown above this setting's section.
            pub fn section(self) -> &'static str {
                match self {
                    $( Self::$variant => $section, )*
                }
            }

            /// The short row label.
            pub fn label(self) -> &'static str {
                match self {
                    $( Self::$variant => $label, )*
                }
            }

            /// The sentence the overlay shows for the highlighted row.
            pub fn description(self) -> &'static str {
                match self {
                    $( Self::$variant => $description, )*
                }
            }

            /// A note for fields that do not apply live, shown beside the description.
            pub fn restart_note(self) -> Option<&'static str> {
                match self {
                    $( Self::$variant => settings_catalogue!(@restart $($restart)?), )*
                }
            }

            /// How the overlay edits this field.
            pub fn kind(self) -> SettingKind {
                match self {
                    $( Self::$variant => $kind, )*
                }
            }

            /// Reads the field from `config`.
            pub fn get(self, config: &Config) -> SettingValue {
                match self {
                    $( Self::$variant => ($get)(config), )*
                }
            }

            /// Validates and writes `value` into `config`.
            pub fn set(self, config: &mut Config, value: &SettingValue) -> Result<()> {
                self.validate(value)?;
                match self {
                    $( Self::$variant => ($set)(config, value), )*
                }
            }
        }
    };
    (@restart) => { None };
    (@restart $restart:literal) => { Some($restart) };
    (@count $($variant:ident),*) => {
        <[()]>::len(&[$( settings_catalogue!(@unit $variant)),*])
    };
    (@unit $variant:ident) => { () };
}

settings_catalogue! {
    UiFrameRate => {
        section: "Interface",
        label: "Frame rate",
        description: "Target frames per second for the TUI; 0 removes the cap.",
        restart: "takes effect on restart",
        kind: SettingKind::Number {
            min: 0,
            max: u64::from(u32::MAX),
        },
        get: |config: &Config| SettingValue::Number(u64::from(config.ui.frame_rate)),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.frame_rate = to_u32(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    UiSidebar => {
        section: "Interface",
        label: "Sidebar",
        description: "Default sidebar expansion: auto, expanded, or collapsed.",
        kind: SettingKind::Choice {
            choices: SIDEBAR_CHOICES,
            allow_unset: false,
        },
        get: |config: &Config| SettingValue::Choice(Some(
                match config.ui.sidebar {
                    SidebarPref::Auto => "auto",
                    SidebarPref::Expanded => "expanded",
                    SidebarPref::Collapsed => "collapsed",
                }
                .to_string(),
        )),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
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
            Ok(())
        },
    },
    UiCopyOnSelect => {
        section: "Interface",
        label: "Copy on select",
        description: "Copy a chat selection to the clipboard when the drag ends.",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.ui.copy_on_select),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.copy_on_select = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    UiNotifyToast => {
        section: "Notifications",
        label: "Desktop toast",
        description: "Show a desktop notification when a turn finishes or waits.",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.ui.notify.toast),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.notify.toast = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    UiNotifySound => {
        section: "Notifications",
        label: "Notification sound",
        description: "Play a sound when a turn finishes, fails, or waits.",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.ui.notify.sound),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.notify.sound = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    UiNotifySoundFile => {
        section: "Notifications",
        label: "Sound file",
        description: "Pin one audio file for finished and waiting turns.",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(
            config
            .ui
            .notify
            .sound_file
            .as_ref()
            .map(|path| path.display().to_string()),
        ),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.notify.sound_file = optional_path(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    UiNotifyErrorSoundFile => {
        section: "Notifications",
        label: "Error sound file",
        description: "Pin one audio file for failed turns.",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(
            config
            .ui
            .notify
            .error_sound_file
            .as_ref()
            .map(|path| path.display().to_string()),
        ),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.notify.error_sound_file =
            optional_path(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    UiTitleMaxChars => {
        section: "Title",
        label: "Title max chars",
        description: "Cap on the characters of a generated session title.",
        kind: SettingKind::Number {
            min: 1,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.ui.title.max_chars as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.title.max_chars = to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    UiTitleAutoGen => {
        section: "Title",
        label: "Auto-generate title",
        description: "Draft a new session's title with an LLM on the first prompt.",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.ui.title.auto_gen),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.title.auto_gen = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    UiTitleProvider => {
        section: "Title",
        label: "Title provider",
        description: "Provider connection the title call runs on.",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.ui.title.provider.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.title.provider = optional_string(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    UiTitleModel => {
        section: "Title",
        label: "Title model",
        description: "Model id the title call runs on.",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.ui.title.model.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.title.model = optional_string(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    UiTitleSystemPrompt => {
        section: "Title",
        label: "Title prompt",
        description: "System prompt for the title call.",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.ui.title.system_prompt.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.title.system_prompt =
            optional_prompt(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    AssistedByFormat => {
        section: "Assisted-By",
        label: "Format",
        description: "Minijinja template for the Assisted-By trailer: `agent`, `models` (`code`, `scene`), `codes`.",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.assisted_by.format.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            let format = optional_string(value.clone().text().unwrap_or(None))?;
            if let Some(template) = &format {
                crate::assisted_by::validate_format(template).map_err(setting_error)?;
            }
            config.assisted_by.format = format;
            Ok(())
        },
    },
    UiImageProtocol => {
        section: "Interface",
        label: "Image protocol",
        description: "Graphics protocol for images; auto detects it from the terminal.",
        kind: SettingKind::Choice {
            choices: IMAGE_PROTOCOL_CHOICES,
            allow_unset: true,
        },
        get: |config: &Config| SettingValue::Choice(
            config
            .ui
            .image
            .protocol
            .map(|protocol| protocol.as_str().to_string()),
        ),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            let choice = value.clone().choice().unwrap_or(None);
            config.ui.image.protocol = match choice {
                None => None,
                Some(name) => Some(ImageProtocol::parse(&name).ok_or_else(|| {
                            setting_error(format!("unknown image protocol `{name}`"))
                    })?),
    };
Ok(())
},
    },
    UiImageCellSize => {
        section: "Interface",
        label: "Image cell size",
        description: "Terminal font cell size in pixels, width x height; auto derives it.",
        kind: SettingKind::CellSize,
        get: |config: &Config| SettingValue::CellSize(config.ui.image.cell_size),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.ui.image.cell_size = value.clone().cell_size().unwrap_or(None);
            Ok(())
        },
    },
    DbGlobalStore => {
        section: "Database",
        label: "Global store",
        description: "Share one session store across every workspace.",
        restart: "the store path is chosen at startup",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.db.global_store),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.db.global_store = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    EmbeddingDisabled => {
        section: "Embeddings",
        label: "Embeddings off",
        description: "Turn semantic search embeddings off.",
        restart: "embeddings are wired at startup",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.embedding.disabled),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.embedding.disabled = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    EmbeddingProvider => {
        section: "Embeddings",
        label: "Embedding provider",
        description: "Provider connection used for embeddings.",
        restart: "embeddings are wired at startup",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.embedding.provider.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.embedding.provider = optional_string(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    EmbeddingModel => {
        section: "Embeddings",
        label: "Embedding model",
        description: "Embedding model id.",
        restart: "embeddings are wired at startup",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.embedding.model.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.embedding.model = optional_string(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    EmbeddingDimensions => {
        section: "Embeddings",
        label: "Embedding dimensions",
        description: "Embedding vector dimensions.",
        restart: "embeddings are wired at startup",
        kind: SettingKind::OptionalNumber {
            min: 1,
            max: u64::from(u32::MAX),
        },
        get: |config: &Config| SettingValue::OptionalNumber(config.embedding.dimensions.map(u64::from)),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.embedding.dimensions = match value.clone().optional_number().unwrap_or(None)
            {
                None => None,
                Some(n) => Some(to_u32(n)?),
            };
            Ok(())
        },
    },
    AgentMaxTurns => {
        section: "Agent",
        label: "Max turns",
        description: "Maximum turns per request; 0 is unlimited.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.agent.max_turns as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.agent.max_turns = to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    AgentWorkerMaxTurns => {
        section: "Agent",
        label: "Worker max turns",
        description: "Maximum turns for a subagent worker; 0 is unlimited.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.agent.worker_max_turns as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.agent.worker_max_turns =
            to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    AttachmentsMaxImages => {
        section: "Attachments",
        label: "Max images",
        description: "How many images one user message may carry.",
        kind: SettingKind::Number { min: 1, max: 128 },
        get: |config: &Config| SettingValue::Number(config.attachments.max_images as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.attachments.max_images =
            to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    AttachmentsImageBudget => {
        section: "Attachments",
        label: "Image budget (MiB)",
        description: "MiB of image payload one streaming request may carry.",
        kind: SettingKind::Number { min: 1, max: 4096 },
        get: |config: &Config| SettingValue::Number(config.attachments.image_budget as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.attachments.image_budget =
            to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    AttachmentsImageEdge => {
        section: "Attachments",
        label: "Image edge (px)",
        description: "Longest edge in pixels that images are downscaled to.",
        kind: SettingKind::Number { min: 32, max: 8000 },
        get: |config: &Config| SettingValue::Number(u64::from(config.attachments.image_edge)),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.attachments.image_edge = to_u32(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    AttachmentsOfficeConverter => {
        section: "Attachments",
        label: "Office converter",
        description: "Program that converts legacy .doc/.ppt files (e.g. soffice).",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.attachments.office_converter.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.attachments.office_converter =
            optional_string(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    AttachmentsClipboardCommand => {
        section: "Attachments",
        label: "Clipboard command",
        description: "Program that prints the clipboard image to standard output.",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.attachments.clipboard_command.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.attachments.clipboard_command =
            optional_string(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    ContextDisabled => {
        section: "Context",
        label: "Context management off",
        description: "Turn context trimming and compaction off.",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.context.disabled),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.context.disabled = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    ContextReserved => {
        section: "Context",
        label: "Reserved tokens",
        description: "Tokens reserved for the reply and safety buffer; 0 derives it.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.context.reserved),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.context.reserved = value.clone().number().unwrap_or_default();
            Ok(())
        },
    },
    ContextKeepRecentTokens => {
        section: "Context",
        label: "Keep recent tokens",
        description: "Tokens kept verbatim as the recent tail; 0 derives it.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.context.keep_recent_tokens),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.context.keep_recent_tokens = value.clone().number().unwrap_or_default();
            Ok(())
        },
    },
    ContextToolOutputMaxChars => {
        section: "Context",
        label: "Tool output max chars",
        description: "Maximum characters of a tool result sent to the model; 0 disables.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.context.tool_output_max_chars as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.context.tool_output_max_chars =
            to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    ContextToolOutputMaxBytes => {
        section: "Context",
        label: "Tool output max bytes",
        description: "Maximum bytes of a tool result sent to the model; 0 disables.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.context.tool_output_max_bytes as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.context.tool_output_max_bytes =
            to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    ContextPruneToolResults => {
        section: "Context",
        label: "Prune tool results",
        description: "Replace stale tool results with a one-line skeleton in requests.",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.context.prune_tool_results),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.context.prune_tool_results = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    ContextTranscriptDir => {
        section: "Context",
        label: "Transcript dir",
        description: "Directory compaction spills old transcript regions to.",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.context.transcript_dir.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.context.transcript_dir =
            optional_string(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    ContextFallbackContextLength => {
        section: "Context",
        label: "Fallback context length",
        description: "Context length assumed when the catalog knows no window for the model.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.context.fallback_context_length),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.context.fallback_context_length = value.clone().number().unwrap_or_default();
            Ok(())
        },
    },
    ShellPath => {
        section: "Shell",
        label: "Shell path",
        description: "Shell executable `run_shell` runs commands through.",
        restart: "the shell is resolved at startup",
        kind: SettingKind::OptionalText,
        get: |config: &Config| SettingValue::OptionalText(config.shell.path.clone()),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.shell.path = optional_string(value.clone().text().unwrap_or(None))?;
            Ok(())
        },
    },
    RetryMaxRetries => {
        section: "Retry",
        label: "Max retries",
        description: "Auto-retry attempts per connection failure; 0 disables.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.retry.max_retries as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.retry.max_retries = to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    SkillsDisabled => {
        section: "Skills",
        label: "Skills off",
        description: "Do not load or offer skills.",
        restart: "run /reload or restart to re-discover skills",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.skills.disabled),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.skills.disabled = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
    CodemodeEnabled => {
        section: "Code Mode",
        label: "Code Mode offered",
        description: "Whether the scripting tool is offered: on, auto, or off.",
        kind: SettingKind::Choice {
            choices: CODEMODE_ENABLED_CHOICES,
            allow_unset: false,
        },
        get: |config: &Config| SettingValue::Choice(Some(
                match config.codemode.enabled {
                    CodemodeEnabled::On => "on",
                    CodemodeEnabled::Auto => "auto",
                    CodemodeEnabled::Off => "off",
                }
                .to_string(),
        )),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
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
            Ok(())
        },
    },
    CodemodeMode => {
        section: "Code Mode",
        label: "Code Mode mode",
        description: "How tools stay in the model's roster: declared, builtins, only.",
        kind: SettingKind::Choice {
            choices: CODEMODE_MODE_CHOICES,
            allow_unset: false,
        },
        get: |config: &Config| SettingValue::Choice(Some(config.codemode.mode.as_str().to_string())),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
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
            Ok(())
        },
    },
    CodemodeInlineBudget => {
        section: "Code Mode",
        label: "Inline budget",
        description: "Estimated tokens of inlined tool declarations.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.codemode.inline_budget as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.codemode.inline_budget =
            to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    CodemodeTimeoutMs => {
        section: "Code Mode",
        label: "Timeout (ms)",
        description: "Wall-clock budget for one script in ms; 0 is none.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.codemode.timeout_ms),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.codemode.timeout_ms = value.clone().number().unwrap_or_default();
            Ok(())
        },
    },
    CodemodeMaxOperations => {
        section: "Code Mode",
        label: "Operation limit",
        description: "Rhai operations per script; 0 is unlimited.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.codemode.max_operations),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.codemode.max_operations = value.clone().number().unwrap_or_default();
            Ok(())
        },
    },
    CodemodeMaxToolCalls => {
        section: "Code Mode",
        label: "Tool calls per script",
        description: "Nested tool calls per script; 0 is unlimited.",
        kind: SettingKind::Number {
            min: 0,
            max: UNBOUNDED,
        },
        get: |config: &Config| SettingValue::Number(config.codemode.max_tool_calls as u64),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.codemode.max_tool_calls =
            to_usize(value.clone().number().unwrap_or_default())?;
            Ok(())
        },
    },
    CodemodeStore => {
        section: "Code Mode",
        label: "Keep script state",
        description: "Expose `store`/`load` so script state survives between scripts.",
        kind: SettingKind::Bool,
        get: |config: &Config| SettingValue::Bool(config.codemode.store),
        set: |config: &mut Config, value: &SettingValue| -> Result<()> {
            config.codemode.store = value.clone().bool().unwrap_or_default();
            Ok(())
        },
    },
}

const UNBOUNDED: u64 = u64::MAX;

const SIDEBAR_CHOICES: &[&str] = &["auto", "expanded", "collapsed"];
const IMAGE_PROTOCOL_CHOICES: &[&str] = &["halfblocks", "kitty", "sixel", "iterm2"];
const CODEMODE_ENABLED_CHOICES: &[&str] = &["on", "auto", "off"];
const CODEMODE_MODE_CHOICES: &[&str] = &["declared", "declare-builtin", "only"];

impl SettingId {
    /// The value a freshly created [`Config`] gives the field.
    pub fn default_value(self) -> SettingValue {
        self.get(&Config::default())
    }

    /// Whether `config` holds the field's default value (and so writes no node).
    pub fn is_default(self, config: &Config) -> bool {
        self.get(config) == self.default_value()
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
    fn assisted_by_format_setting_validates_and_clears() {
        let id = SettingId::AssistedByFormat;
        let template = r#"{{ agent }}:{{ codes | join(", ") }}"#;
        let mut config = Config::default();
        id.set(
            &mut config,
            &SettingValue::OptionalText(Some(template.to_string())),
        )
        .unwrap();
        assert_eq!(config.assisted_by.format.as_deref(), Some(template));

        let err = id
            .set(
                &mut config,
                &SettingValue::OptionalText(Some("{{ agent".to_string())),
            )
            .unwrap_err();
        assert!(matches!(err, ConfigError::Setting(_)));
        assert_eq!(
            config.assisted_by.format.as_deref(),
            Some(template),
            "a rejected template changes nothing"
        );

        id.set(
            &mut config,
            &SettingValue::OptionalText(Some("   ".to_string())),
        )
        .unwrap();
        assert_eq!(config.assisted_by.format, None);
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
