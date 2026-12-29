//! The root [`Config`] type and its load/save chain.

use std::path::PathBuf;

use super::layer::*;
use super::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub ui: UiPrefs,

    /// `db { … }` — where session data lives.
    pub db: DbConfig,

    pub embedding: EmbeddingConfig,

    pub agent: AgentConfig,

    /// `assisted-by { … }` — the format of the `Assisted-By:` trailer the
    /// `/assisted-by` command shows and copies. The default is
    /// `Assisted-By: <agent>:<model-code>[, <model-code>…]`; see
    /// [`AssistedByConfig`].
    pub assisted_by: AssistedByConfig,

    /// `attachments { … }` — what composing attachments allows and
    /// its external legacy-converter escape hatch (see [`AttachmentsConfig`]).
    pub attachments: AttachmentsConfig,

    pub lsp: LspConfigRepr,

    pub skills: SkillsConfig,

    /// `default-providers { … }` — per-connection-type provider preference
    /// for `<provider_kind>/<model>` overrides (see [`DefaultProvidersConfig`]).
    pub default_providers: DefaultProvidersConfig,

    pub context: ContextConfig,

    pub shell: ShellConfig,

    /// `retry { … }` — auto-retry for provider connection failures.
    pub retry: RetryConfig,

    /// `keys { … }` — per-action overrides for the TUI's key bindings. Absent
    /// actions keep their built-in defaults; see [`KeysConfig`].
    pub keys: KeysConfig,

    pub registries: RegistriesConfig,

    pub tools: ToolsConfig,

    /// `codemode { … }` — one tool that runs a Rhai script, where the script
    /// calls the other tools. Intermediate results stay in the script, so
    /// several dependent calls cost one round trip and one summary.
    ///
    /// Offered by default, in `declare-builtin` mode, which keeps the roster's
    /// own tools callable and puts the configured ones (stdio `tool` entries and
    /// MCP servers) behind a script. `codemode { disabled #true }` turns it off
    /// and `disabled "auto"` narrows it to the turns that have a configured
    /// source — see [`CodemodeConfig::is_enabled`].
    pub codemode: CodemodeConfig,

    /// `decisions { … }` — named, reusable questions for decision models,
    /// already stacked across the config chain. A permission rule or a tool
    /// names one of these instead of restating the question.
    ///
    /// The feature is off unless the section turns it on (`enabled #true`);
    /// see [`DecisionsConfig::is_enabled`].
    pub decisions: DecisionsConfig,

    /// `ranking { … }` — which `decisions` entry ranks the options a
    /// `question` asks about, already stacked across the config chain. A scene
    /// may name its own entry (or turn ranking off) on top of this.
    ///
    /// Ranking is cosmetic: a decision that is missing, of the wrong kind, or
    /// unreachable leaves the options exactly as the tool asked them.
    pub ranking: RankingConfig,

    pub permissions: PermissionsConfig,

    /// `scenes { … }` — the named scenes defined by the config chain,
    /// already stacked. The runtime scene set additionally layers the
    /// `scene.d` drop-in dirs on top and resolves same-level conflicts
    /// (see [`Self::load_scenes`]).
    pub scenes: ScenesConfig,

    /// The config chain's `scenes` per layer, highest priority first (the
    /// local layers, then the global one; an explicit `--config` file is the
    /// single layer). [`Self::load_scenes`] needs the layers to tell the
    /// global level from the local one and to detect same-level conflicts;
    /// `scenes` above stays the plain chain merge for save fidelity.
    pub scene_sources: Vec<SceneSource>,

    /// `themes { … }` — the named themes defined by the config chain,
    /// already stacked. The runtime theme set additionally layers the
    /// `themes.d` drop-in dirs on top and resolves same-level conflicts
    /// (see [`Self::load_themes`]).
    pub themes: ThemesConfig,

    /// The config chain's `themes` per layer, highest priority first (the
    /// local layers, then the global one; an explicit `--config` file is the
    /// single layer). [`Self::load_themes`] needs the layers to tell the
    /// global level from the local one and to detect same-level conflicts;
    /// `themes` above stays the plain chain merge for save fidelity.
    pub theme_sources: Vec<ThemeSource>,
}

impl Config {
    pub fn config_path() -> Result<PathBuf> {
        Ok(config_dir()?.join(CONFIG_FILE_NAME))
    }

    /// `$cwd/shuvarie.kdl` and `$cwd/.shuvarie/config.kdl` (`-dev` suffixed
    /// in debug builds), in priority order above the global config.
    pub fn local_config_candidates(cwd: &std::path::Path) -> [PathBuf; 2] {
        [
            cwd.join(LOCAL_CONFIG_FILE_NAME),
            cwd.join(WORKSPACE_DIR_NAME).join(CONFIG_FILE_NAME),
        ]
    }

    /// Loads the config from the priority chain: `$cwd/shuvarie.kdl`, then
    /// `$cwd/.shuvarie/config.kdl`, then the global config. Every existing
    /// file is merged layer by layer: per top-level section the
    /// highest-priority file defining it wins wholesale (except
    /// `lsp.servers` and `registries`, which merge key-by-key, and
    /// `permissions`, whose verbs take the highest-priority layer that sets
    /// them while its rule lists stack highest-priority-first over the
    /// built-in rules). With no file present this returns `Default`. Debug
    /// builds read the `-dev` suffixed names (`shuvarie-dev.kdl`,
    /// `.shuvarie-dev`, `~/.config/shuvarie-dev`).
    pub fn load() -> Result<Self> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let mut paths = Self::local_config_candidates(&cwd)
            .into_iter()
            .map(|path| (path, true))
            .collect::<Vec<_>>();
        paths.push((Self::config_path()?, false));
        Self::load_chain(&paths)
    }

    /// Like [`Self::load`], but the workspace config layers only load when
    /// the `configs` trust category is granted; the global config always
    /// loads. Used with the workspace-trust decision made at startup.
    pub fn load_trusted(
        cwd: &std::path::Path,
        grants: &crate::trusts::TrustGrants,
    ) -> Result<Self> {
        Self::load_chain(&Self::trusted_chain_paths(
            cwd,
            grants,
            &Self::config_path()?,
        ))
    }

    /// The priority chain for a trust decision: the workspace config layers
    /// only when `configs` is granted, then the global config.
    pub(crate) fn trusted_chain_paths(
        cwd: &std::path::Path,
        grants: &crate::trusts::TrustGrants,
        global: &std::path::Path,
    ) -> Vec<(PathBuf, bool)> {
        let mut paths = Vec::new();
        if grants.allows(crate::trusts::Category::Configs) {
            paths.extend(
                Self::local_config_candidates(cwd)
                    .into_iter()
                    .map(|path| (path, true)),
            );
        }
        paths.push((global.to_path_buf(), false));
        paths
    }

    /// The global `scene.d` drop-in dir.
    pub fn global_scene_dir() -> Result<PathBuf> {
        Ok(config_dir()?.join(SCENE_DIR_NAME))
    }

    /// The workspace-root `scene.d` drop-in dir (next to `shuvarie.kdl`).
    pub fn root_scene_dir(cwd: &std::path::Path) -> PathBuf {
        cwd.join(SCENE_DIR_NAME)
    }

    /// The workspace `scene.d` drop-in dir.
    pub fn workspace_scene_dir(cwd: &std::path::Path) -> PathBuf {
        cwd.join(WORKSPACE_DIR_NAME).join(SCENE_DIR_NAME)
    }

    /// The global `themes.d` drop-in dir.
    pub fn global_themes_dir() -> Result<PathBuf> {
        Ok(config_dir()?.join(THEMES_DIR_NAME))
    }

    /// The workspace-root `themes.d` drop-in dir (next to `shuvarie.kdl`).
    pub fn root_themes_dir(cwd: &std::path::Path) -> PathBuf {
        cwd.join(THEMES_DIR_NAME)
    }

    /// The workspace `themes.d` drop-in dir.
    pub fn workspace_themes_dir(cwd: &std::path::Path) -> PathBuf {
        cwd.join(WORKSPACE_DIR_NAME).join(THEMES_DIR_NAME)
    }

    /// Loads the `*.kdl` theme drop-ins of `dir` as one level (sorted by
    /// filename; a missing or empty dir yields an empty set; a file that
    /// fails to read or parse is skipped with a warning).
    pub fn load_theme_dir(dir: &std::path::Path) -> ThemeSet {
        let (sources, mut warnings) = load_theme_dir_in(dir, false);
        let (themes, merge_warnings) = merge_theme_level("theme dir", &sources);
        warnings.extend(merge_warnings);
        ThemeSet { themes, warnings }
    }

    /// Loads the `*.kdl` scene drop-ins of `dir` as one level (sorted by
    /// filename; a missing or empty dir yields an empty set; a file that
    /// fails to read or parse is skipped with a warning).
    pub fn load_scene_dir(dir: &std::path::Path) -> SceneSet {
        let (sources, mut warnings) = load_scene_dir_in(dir, false);
        let (scenes, merge_warnings) = merge_level("scene dir", &sources);
        warnings.extend(merge_warnings);
        SceneSet { scenes, warnings }
    }

    /// The runtime scene set for an app run, built from two levels. The
    /// global level is the chain's global config layer (recorded per source
    /// at load time) plus the global `scene.d` drop-ins. The local level is
    /// the chain's local layers — or the explicit `--config` file as the
    /// single layer, replacing the global config layer — plus the workspace
    /// `scene.d` drop-ins (the workspace-root `./scene.d` first, then the
    /// nested `<WORKSPACE_DIR_NAME>/scene.d`), which load only when the
    /// `configs` trust category is granted and no explicit config was named;
    /// with an explicit config the drop-in dir next to that file is used.
    /// A drop-in file that fails to read or parse is skipped with a warning.
    /// Within a level a scene name must be unique: a name defined by more
    /// than one source is a conflict reported in `SceneSet::warnings` and
    /// neither copy loads. Across levels the local level overrides the
    /// global one field-wise per scene name, and the built-in Default scene
    /// stays the fallback when a name resolves nowhere.
    pub fn load_scenes(
        config: &Config,
        cwd: &std::path::Path,
        grants: &crate::trusts::TrustGrants,
        explicit: Option<&std::path::Path>,
    ) -> Result<SceneSet> {
        let mut sources = config.scene_sources.clone();
        if sources.is_empty() {
            sources.push(SceneSource {
                label: "config.kdl".to_string(),
                scenes: config.scenes.clone(),
                local: false,
            });
        }
        let (local_layers, mut global_layers): (Vec<SceneSource>, Vec<SceneSource>) =
            sources.into_iter().partition(|source| source.local);
        if explicit.is_some() {
            global_layers.clear();
        }
        let global_layer = global_layers.pop();
        let granted = explicit.is_none() && grants.allows(crate::trusts::Category::Configs);
        let dropin_dirs: Vec<PathBuf> = if explicit.is_some() {
            vec![
                explicit
                    .map(|path| {
                        path.parent()
                            .unwrap_or_else(|| std::path::Path::new("."))
                            .join(SCENE_DIR_NAME)
                    })
                    .unwrap_or_default(),
            ]
        } else if granted {
            vec![Self::root_scene_dir(cwd), Self::workspace_scene_dir(cwd)]
        } else {
            Vec::new()
        };
        Ok(scene_set_from_levels(
            global_layer,
            local_layers,
            &Self::global_scene_dir()?,
            &dropin_dirs,
        ))
    }

    /// The runtime theme set for an app run, built from two levels: the same
    /// layout as [`Self::load_scenes`] with `themes.d` drop-in dirs — the
    /// global level is the chain's global config layer plus the global
    /// `themes.d`, the local level is the chain's local layers (or the
    /// explicit `--config` file as the single layer) plus the workspace
    /// `themes.d` dirs (the workspace-root `./themes.d` first, then the
    /// nested `<WORKSPACE_DIR_NAME>/themes.d`), which load only when the
    /// `configs` trust category is granted and no explicit config was named;
    /// with an explicit config the drop-in dir next to that file is used.
    /// Within a level a theme name must be unique: a name defined by more
    /// than one source is a conflict reported in `ThemeSet::warnings` and
    /// neither copy loads. Across levels the local level overrides the
    /// global one key-wise per theme name, and the built-in Faerun theme
    /// stays the fallback when `ui.theme` resolves nowhere.
    pub fn load_themes(
        config: &Config,
        cwd: &std::path::Path,
        grants: &crate::trusts::TrustGrants,
        explicit: Option<&std::path::Path>,
    ) -> Result<ThemeSet> {
        let mut sources = config.theme_sources.clone();
        if sources.is_empty() {
            sources.push(ThemeSource {
                label: "config.kdl".to_string(),
                themes: config.themes.clone(),
                local: false,
            });
        }
        let (local_layers, mut global_layers): (Vec<ThemeSource>, Vec<ThemeSource>) =
            sources.into_iter().partition(|source| source.local);
        if explicit.is_some() {
            global_layers.clear();
        }
        let global_layer = global_layers.pop();
        let granted = explicit.is_none() && grants.allows(crate::trusts::Category::Configs);
        let dropin_dirs: Vec<PathBuf> = if explicit.is_some() {
            vec![
                explicit
                    .map(|path| {
                        path.parent()
                            .unwrap_or_else(|| std::path::Path::new("."))
                            .join(THEMES_DIR_NAME)
                    })
                    .unwrap_or_default(),
            ]
        } else if granted {
            vec![Self::root_themes_dir(cwd), Self::workspace_themes_dir(cwd)]
        } else {
            Vec::new()
        };
        Ok(theme_set_from_levels(
            global_layer,
            local_layers,
            &Self::global_themes_dir()?,
            &dropin_dirs,
        ))
    }
    pub(crate) fn load_chain(paths: &[(PathBuf, bool)]) -> Result<Self> {
        let mut config = Self::default();
        let mut layers = Vec::new();
        let mut permissions = Vec::new();
        let mut decisions = Vec::new();
        let mut ranking = Vec::new();
        let mut scene_sources = Vec::new();
        let mut theme_sources = Vec::new();
        for (path, local) in paths {
            if let Some(mut layer) = read_layer(path)? {
                let label = source_label(path);
                let has_permissions = layer.sections.contains("permissions");
                let has_decisions = layer.sections.contains("decisions");
                let has_ranking = layer.sections.contains("ranking");
                let config = &mut layer.config;
                scene_sources.push(SceneSource {
                    label: label.clone(),
                    scenes: std::mem::take(&mut config.scenes),
                    local: *local,
                });
                theme_sources.push(ThemeSource {
                    label,
                    themes: std::mem::take(&mut config.themes),
                    local: *local,
                });
                if has_permissions {
                    permissions.push(std::mem::take(&mut config.permissions));
                }
                if has_decisions {
                    decisions.push(std::mem::take(&mut config.decisions));
                }
                if has_ranking {
                    ranking.push(std::mem::take(&mut config.ranking));
                }
                layers.push(layer);
            }
        }
        // `paths` runs highest priority first, while `merge_layer` overwrites a
        // section wholesale: apply the lowest layer first so the highest one
        // ends up owning the sections it defines.
        for layer in layers.into_iter().rev() {
            merge_layer(&mut config, layer);
        }
        config.permissions = stack_permissions(permissions);
        config.decisions = stack_decisions(decisions);
        config.ranking = stack_ranking(ranking);
        let layers: Vec<ScenesConfig> = scene_sources.iter().map(|s| s.scenes.clone()).collect();
        config.scenes = stack_scenes(layers);
        config.scene_sources = scene_sources;
        let layers: Vec<ThemesConfig> = theme_sources.iter().map(|s| s.themes.clone()).collect();
        config.themes = stack_themes(layers);
        config.theme_sources = theme_sources;
        Ok(config)
    }

    /// Loads exactly the given file, ignoring the priority chain. Unlike the
    /// chain, a missing file is an error: the user named this file
    /// explicitly (`--config`).
    pub fn load_explicit(path: &std::path::Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => {
                let mut config = config_kdl::from_kdl(&contents)?;
                config.scene_sources = vec![SceneSource {
                    label: source_label(path),
                    scenes: config.scenes.clone(),
                    local: true,
                }];
                config.theme_sources = vec![ThemeSource {
                    label: source_label(path),
                    themes: config.themes.clone(),
                    local: true,
                }];
                Ok(config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(ConfigError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("config file not found: {}", path.display()),
                )))
            }
            Err(e) => Err(ConfigError::Io(e)),
        }
    }

    pub fn load_from(path: &std::path::Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => config_kdl::from_kdl(&contents),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError::Io(e)),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &std::path::Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, config_kdl::to_kdl(self)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
