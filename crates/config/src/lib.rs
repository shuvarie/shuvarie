//! Shuvarie configuration: the KDL config schema, its layering, and the
//! per-user trust, connection and key-binding state.

mod assisted_by;
mod config;
mod config_kdl;
mod connections;
mod connections_kdl;
mod decisions;
mod error;
mod kdl_util;
mod keys;
mod layer;
mod paths;
mod permissions;
mod prefs;
mod ranking;
mod scenes;
mod settings;
mod themes;
mod tools;
mod trusts;
mod trusts_kdl;

pub use self::assisted_by::{
    AGENT_NAME, AssistedByConfig, AssistedByModel, DEFAULT_FORMAT, validate_format,
};
pub use self::config::*;
pub use self::connections::{
    Active, Connections, DecisionActive, DecisionProviderConfig, ProviderConfig, normalize_env_name,
};
pub use self::decisions::{
    DecisionConfig, DecisionLevel, DecisionOption, DecisionType, DecisionsConfig,
};
pub use self::keys::{Key, KeyAction, KeyChord, KeyModifiers, KeyParseError, KeysConfig};
pub use self::paths::*;
pub use self::permissions::*;
pub use self::prefs::*;
pub use self::ranking::RankingConfig;
pub use self::scenes::*;
pub use self::settings::{
    SettingEdit, SettingId, SettingKind, SettingValue, SettingsScope, SettingsSnapshot,
};
pub use self::themes::*;
pub use self::tools::*;
pub use self::trusts::{Category, ScanItem, TrustFile, TrustGrants, WorkspaceScan, WorkspaceTrust};
pub use error::{ConfigError, ConfigParseError, Result};

pub(crate) use self::layer::theme_key_label;
pub(crate) use self::prefs::DEFAULT_TITLE_MAX_CHARS;

const CONFIG_DIR_NAME: &str = if cfg!(debug_assertions) {
    "shuvarie-dev"
} else {
    "shuvarie"
};
const CONFIG_FILE_NAME: &str = "config.kdl";
const LOCAL_CONFIG_FILE_NAME: &str = if cfg!(debug_assertions) {
    "shuvarie-dev.kdl"
} else {
    "shuvarie.kdl"
};
pub const WORKSPACE_DIR_NAME: &str = if cfg!(debug_assertions) {
    ".shuvarie-dev"
} else {
    ".shuvarie"
};

/// The global data directory name (`shuvarie`, or `shuvarie-dev` in debug
/// builds): the per-user data dir holding the shared global store DB and the
/// directory-session map when `db { global-store }` is enabled.
pub const DATA_DIR_NAME: &str = if cfg!(debug_assertions) {
    "shuvarie-dev"
} else {
    "shuvarie"
};

/// The `scene.d` drop-in dir name, next to each config directory: a global
/// `<config_dir>/scene.d` and a workspace `<WORKSPACE_DIR_NAME>/scene.d`.
pub const SCENE_DIR_NAME: &str = "scene.d";

/// The `themes.d` drop-in dir name, next to each config directory: a global
/// `<config_dir>/themes.d` and a workspace `<WORKSPACE_DIR_NAME>/themes.d`.
pub const THEMES_DIR_NAME: &str = "themes.d";

/// Context-file candidates for one directory, in priority order: an
/// `AGENTS.override.md` replaces the plain files in its directory, and
/// `CLAUDE.md` is the fallback for projects written for other agents.
pub const CONTEXT_FILE_CANDIDATES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];
