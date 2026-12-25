use super::*;

/// The one config field a command changed, replayed onto the target file's own
/// layer by [`persist`].
///
/// The core's `Config` is the whole chain merged: the workspace layers over the
/// global file, plus the built-in permission baseline (`stack_permissions`).
/// Writing that merge to a file would copy a workspace's `permissions` section
/// into the user's global config and re-stack the built-in path rules on every
/// save, so a save loads the target file by itself and applies only the change
/// the command actually made.
#[derive(Clone, Copy)]
pub(super) enum ConfigEdit<'a> {
    /// No config field changed (a connections-only save).
    Unchanged,
    /// `ui.theme` was set; `None` returns to the terminal-mode default.
    UiTheme(&'a Option<String>),
    /// The `/codemode` switches were set. The numeric budgets and tool
    /// overrides are not reachable from the overlays and stay as the file has
    /// them.
    Codemode {
        enabled: shuvarie_config::CodemodeEnabled,
        mode: shuvarie_config::CodemodeMode,
        store: bool,
    },
}

impl ConfigEdit<'_> {
    pub(super) fn apply(self, config: &mut Config) {
        match self {
            Self::Unchanged => {}
            Self::UiTheme(theme) => config.ui.theme = theme.clone(),
            Self::Codemode {
                enabled,
                mode,
                store,
            } => {
                config.codemode.enabled = enabled;
                config.codemode.mode = mode;
                config.codemode.store = store;
            }
        }
    }
}

/// Writes `edit` into the config file at `path`. The file is loaded on its own
/// (`Config::load_from`), never as the chain merge: the running config is a
/// merge of every layer over the built-in baseline, and a file only ever owns
/// the sections it defines. A `--config` file and the global config are the
/// same case.
pub(super) fn save_config_layer(path: &Path, edit: ConfigEdit<'_>) -> shuvarie_config::Result<()> {
    let mut layer = Config::load_from(path)?;
    edit.apply(&mut layer);
    layer.save_to(path)
}

/// Reads the config chain the core is running under: the explicit `--config`
/// file when one was given, else the trusted workspace chain over the global
/// config.
pub(super) fn load_core_config(
    workspace_root: &Path,
    trust: &TrustGrants,
    config_path: Option<&Path>,
) -> shuvarie_config::Result<Config> {
    match config_path {
        Some(path) => Config::load_explicit(path),
        None => Config::load_trusted(workspace_root, trust),
    }
}

/// Installs a freshly loaded config and refreshes the values the core cached
/// from it at startup.
pub(super) fn apply_core_config(ctx: &mut CoreCtx, config: Config) {
    ctx.manager_turns = config.agent.effective_max_turns();
    ctx.worker_turns = config.agent.effective_worker_max_turns();
    ctx.max_output_chars = config.context.tool_output_max_chars;
    ctx.max_output_bytes = config.context.tool_output_max_bytes;
    ctx.config = config;
}

/// Builds the `/settings` overlay's view of the config: each layer read on its
/// own, the merged config, the paths, and whether the local layer may be
/// written.
pub(super) fn build_settings_snapshot(
    effective: &Config,
    workspace_root: &Path,
    trust: &TrustGrants,
    config_path: Option<&Path>,
) -> shuvarie_config::Result<SettingsSnapshot> {
    let explicit_config = config_path.is_some();
    let global_path = Config::global_config_path(config_path)?;
    let local_path = Config::local_config_path(workspace_root);
    let global = Config::load_from(&global_path)?;
    let local = if explicit_config {
        Config::default()
    } else {
        Config::load_from(&local_path)?
    };
    let (local_writable, local_readonly_reason) = if explicit_config {
        (
            false,
            Some("an explicit --config file is the only config layer".to_string()),
        )
    } else if !trust.allows(Category::Configs) {
        (
            false,
            Some("this workspace's config files are not trusted".to_string()),
        )
    } else {
        (true, None)
    };
    Ok(SettingsSnapshot {
        global,
        local,
        effective: effective.clone(),
        global_path,
        local_path,
        local_writable,
        local_readonly_reason,
        explicit_config,
    })
}

/// Applies staged settings edits to one layer's own file. The layer is loaded
/// by itself (never the merged chain), edited, and saved, so untouched fields
/// keep exactly what the file already says.
pub(super) fn apply_settings_edits(
    config_path: Option<&Path>,
    workspace_root: &Path,
    trust: &TrustGrants,
    scope: SettingsScope,
    edits: &[SettingEdit],
) -> shuvarie_config::Result<()> {
    let path = match scope {
        SettingsScope::Global => Config::global_config_path(config_path)?,
        SettingsScope::Local => {
            if config_path.is_some() {
                return Err(shuvarie_config::ConfigError::Setting(
                    "an explicit --config file replaces the local config layer".to_string(),
                ));
            }
            if !trust.allows(Category::Configs) {
                return Err(shuvarie_config::ConfigError::Setting(
                    "this workspace's config files are not trusted".to_string(),
                ));
            }
            Config::local_config_path(workspace_root)
        }
    };
    let mut layer = Config::load_from(&path)?;
    for edit in edits {
        match &edit.value {
            Some(value) => edit.id.set(&mut layer, value)?,
            None => edit.id.reset(&mut layer),
        }
    }
    layer.save_to(&path)
}

pub(super) async fn persist(
    config_edit: ConfigEdit<'_>,
    connections: &Connections,
    config_path: Option<&Path>,
    connections_path: Option<&Path>,
    event_tx: &Sender<Event>,
) {
    let config_result = match config_path {
        Some(path) => save_config_layer(path, config_edit),
        None => match Config::config_path() {
            Ok(path) => save_config_layer(&path, config_edit),
            Err(e) => Err(e),
        },
    };
    let connections_result = match connections_path {
        Some(path) => connections.save_to(path),
        None => connections.save(),
    };
    match (config_result, connections_result) {
        (Ok(()), Ok(())) => {
            let _ = event_tx.send(Event::ConfigSaved).await;
        }
        (Err(e), _) | (_, Err(e)) => {
            let _ = event_tx
                .send(Event::ConfigError {
                    error: e.to_string(),
                })
                .await;
        }
    }
}
