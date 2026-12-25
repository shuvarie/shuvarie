//! Where config and state live: platform config/data/state dirs and the
//! `scene.d`/`themes.d` drop-in loaders.

use std::path::{Path, PathBuf};

use super::*;

/// Expands a leading `~` to `home`: a bare `~`, or `~/…` / `~\…`. Anything
/// else — `~user` included, which needs the passwd database — is kept as
/// written, and so is everything when no home directory is known.
pub fn expand_tilde_in(path: &str, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        if path == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

/// [`expand_tilde_in`] against this user's home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    expand_tilde_in(path, dirs::home_dir().as_deref())
}

pub fn config_dir() -> Result<PathBuf> {
    let dir = dirs::config_dir().ok_or_else(|| {
        ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no config directory for this platform",
        ))
    })?;
    Ok(dir.join(CONFIG_DIR_NAME))
}

/// The global data directory (`$XDG_DATA_HOME/shuvarie[-dev]`, i.e.
/// `~/.local/share/shuvarie` on Linux), holding the shared global store DB
/// (`data.db`) and the directory-session map (`session-dir.kdl`).
pub fn data_dir() -> Result<PathBuf> {
    let dir = dirs::data_dir().ok_or_else(|| {
        ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no data directory for this platform",
        ))
    })?;
    Ok(dir.join(DATA_DIR_NAME))
}

/// Relocates [`state_dir`] when set: a harness that spawns cores (and any
/// deployment that keeps its state somewhere of its own choosing) must not
/// write into a real user's state directory.
pub const STATE_HOME_ENV: &str = "SHUVARIE_STATE_HOME";

/// The per-user state directory (`$XDG_STATE_HOME/shuvarie[-dev]`, i.e.
/// `~/.local/state/shuvarie` on Linux), holding data that outlives a session
/// without being configuration — the synced registry snapshot lives here
/// (`providers.json`). Platforms without an XDG state home fall back to their
/// local data directory: `%LOCALAPPDATA%\shuvarie[-dev]` on Windows and
/// `~/Library/Application Support/shuvarie[-dev]` on macOS. [`STATE_HOME_ENV`]
/// replaces the whole path when it is set.
pub fn state_dir() -> Result<PathBuf> {
    let dir = state_home().ok_or_else(|| {
        ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no state directory for this platform",
        ))
    })?;
    Ok(dir.join(DATA_DIR_NAME))
}

/// The platform's state home: the [`STATE_HOME_ENV`] override, else the XDG
/// state directory where the platform has one, else the local storage
/// directory it keeps per-user application data in.
pub(crate) fn state_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(STATE_HOME_ENV).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    dirs::state_dir().or_else(dirs::data_local_dir)
}

/// The sorted `*.kdl` drop-ins of `dir` (a missing or non-directory `dir`
/// yields none).
pub(crate) fn dropin_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "kdl"))
        .collect();
    files.sort();
    files
}

/// One kind of drop-in document (`scene.d` / `themes.d`) whose `*.kdl` files
/// load as level sources, one per top-level block.
trait Dropin: Sized {
    type Block;
    const DIR_NAME: &'static str;
    const DEFAULT_FILE: &'static str;
    fn from_document(contents: &str) -> Result<Vec<Self::Block>>;
    fn source(label: String, block: Self::Block, local: bool) -> Self;
}

impl Dropin for SceneSource {
    type Block = ScenesConfig;
    const DIR_NAME: &'static str = SCENE_DIR_NAME;
    const DEFAULT_FILE: &'static str = "scene.kdl";
    fn from_document(contents: &str) -> Result<Vec<ScenesConfig>> {
        config_kdl::scenes_from_document(contents)
    }
    fn source(label: String, scenes: ScenesConfig, local: bool) -> Self {
        SceneSource {
            label,
            scenes,
            local,
        }
    }
}

impl Dropin for ThemeSource {
    type Block = ThemesConfig;
    const DIR_NAME: &'static str = THEMES_DIR_NAME;
    const DEFAULT_FILE: &'static str = "theme.kdl";
    fn from_document(contents: &str) -> Result<Vec<ThemesConfig>> {
        config_kdl::themes_from_document(contents)
    }
    fn source(label: String, themes: ThemesConfig, local: bool) -> Self {
        ThemeSource {
            label,
            themes,
            local,
        }
    }
}

/// Loads the sorted `*.kdl` drop-ins of `dir` as level sources, one per
/// top-level block of the kind `T` names (a missing or non-directory `dir`
/// yields none). A file that fails to read or parse is skipped with a warning
/// instead of failing the load.
fn load_dropin_dir<T: Dropin>(dir: &std::path::Path, local: bool) -> (Vec<T>, Vec<String>) {
    let mut sources = Vec::new();
    let mut warnings = Vec::new();
    for file in dropin_files(dir) {
        let base = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(T::DEFAULT_FILE);
        let skip = |error: String| format!("{}/{base}: {error} (file skipped)", T::DIR_NAME);
        let contents = match std::fs::read_to_string(&file) {
            Ok(contents) => contents,
            Err(error) => {
                warnings.push(skip(error.to_string()));
                continue;
            }
        };
        let blocks = match T::from_document(&contents) {
            Ok(blocks) => blocks,
            Err(error) => {
                warnings.push(skip(error.to_string()));
                continue;
            }
        };
        let numbered = blocks.len() > 1;
        for (idx, block) in blocks.into_iter().enumerate() {
            let label = if numbered {
                format!("{}/{base} (block {})", T::DIR_NAME, idx + 1)
            } else {
                format!("{}/{base}", T::DIR_NAME)
            };
            sources.push(T::source(label, block, local));
        }
    }
    (sources, warnings)
}

/// Loads the sorted `*.kdl` scene drop-ins of `dir` as level sources, one per
/// top-level `scenes` node.
pub(crate) fn load_scene_dir_in(
    dir: &std::path::Path,
    local: bool,
) -> (Vec<SceneSource>, Vec<String>) {
    load_dropin_dir::<SceneSource>(dir, local)
}

/// Loads the sorted `*.kdl` theme drop-ins of `dir` as level sources, one per
/// top-level `themes` node (a missing or non-directory `dir` yields none). A
/// file that fails to read or parse is skipped with a warning instead of
/// failing the load.
pub(crate) fn load_theme_dir_in(
    dir: &std::path::Path,
    local: bool,
) -> (Vec<ThemeSource>, Vec<String>) {
    let mut sources = Vec::new();
    let mut warnings = Vec::new();
    for file in dropin_files(dir) {
        let base = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("theme.kdl");
        let skip = |error: String| format!("{THEMES_DIR_NAME}/{base}: {error} (file skipped)");
        let contents = match std::fs::read_to_string(&file) {
            Ok(contents) => contents,
            Err(error) => {
                warnings.push(skip(error.to_string()));
                continue;
            }
        };
        let blocks = match config_kdl::themes_from_document(&contents) {
            Ok(blocks) => blocks,
            Err(error) => {
                warnings.push(skip(error.to_string()));
                continue;
            }
        };
        let numbered = blocks.len() > 1;
        for (idx, themes) in blocks.into_iter().enumerate() {
            let label = if numbered {
                format!("{THEMES_DIR_NAME}/{base} (block {})", idx + 1)
            } else {
                format!("{THEMES_DIR_NAME}/{base}")
            };
            sources.push(ThemeSource {
                label,
                themes,
                local,
            });
        }
    }
    (sources, warnings)
}

/// Serializes tests that redirect the global config dir via
/// `XDG_CONFIG_HOME` (process-global env, read by `config_dir()`).
#[cfg(test)]
pub(crate) fn global_dir_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

#[cfg(test)]
mod tests;
