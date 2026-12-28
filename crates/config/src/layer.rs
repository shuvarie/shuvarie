//! Config layering: parsing a file into its sections and merging the
//! chain (global → local → explicit) into one [`Config`].

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use super::*;

/// One parsed config file, plus the top-level section names its file
/// actually defines — absent sections keep their defaults, so the node
/// list is what tells the merge step apart "absent" from "defined".
#[derive(Debug)]
pub(crate) struct ConfigLayer {
    pub(crate) config: Config,
    pub(crate) sections: HashSet<String>,
}

pub(crate) fn parse_layer(contents: &str) -> Result<ConfigLayer> {
    let (config, sections) = config_kdl::from_kdl_with_sections(contents)?;
    Ok(ConfigLayer {
        config,
        sections: sections.into_iter().collect(),
    })
}

pub(crate) fn read_layer(path: &std::path::Path) -> Result<Option<ConfigLayer>> {
    match std::fs::read_to_string(path) {
        Ok(contents) => Ok(Some(parse_layer(&contents)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ConfigError::Io(e)),
    }
}

/// Merges `layer` into `config`. Per top-level section the layer either wins
/// wholesale (its file defines the node) or is ignored entirely (it does
/// not), so locally-set sections intentionally reset untouched fields of that
/// section to defaults. `lsp.servers` merges key-by-key so a file adding one
/// server doesn't shadow the rest; `registries` merges key-by-key per
/// registry name for the same reason. `permissions`, `scenes`, `themes`, and
/// `decisions` are stacked separately by [`stack_permissions`] /
/// [`stack_scenes`] / [`stack_themes`] / [`stack_decisions`] once the whole
/// chain has been read.
pub(crate) fn merge_layer(config: &mut Config, layer: &ConfigLayer) {
    for section in &layer.sections {
        match section.as_str() {
            "ui" => config.ui = layer.config.ui.clone(),
            "db" => config.db = layer.config.db.clone(),
            "embedding" => config.embedding = layer.config.embedding.clone(),
            "agent" => config.agent = layer.config.agent.clone(),
            "assisted-by" => config.assisted_by = layer.config.assisted_by.clone(),
            "attachments" => config.attachments = layer.config.attachments.clone(),
            "skills" => config.skills = layer.config.skills.clone(),
            "default-providers" => {
                config.default_providers = layer.config.default_providers.clone();
            }
            "context" => config.context = layer.config.context.clone(),
            "shell" => config.shell = layer.config.shell.clone(),
            "retry" => config.retry = layer.config.retry.clone(),
            // `keys` merges per action so a local layer can rebind one chord
            // without dropping the global layer's other overrides.
            "keys" => {
                for (action, chords) in &layer.config.keys.bindings {
                    config.keys.bindings.insert(*action, chords.clone());
                }
            }
            "registries" => {
                for (name, entry) in &layer.config.registries.entries {
                    config.registries.entries.insert(name.clone(), *entry);
                }
                for registry in &layer.config.registries.custom {
                    if let Some(existing) = config
                        .registries
                        .custom
                        .iter_mut()
                        .find(|existing| existing.name == registry.name)
                    {
                        *existing = registry.clone();
                    } else {
                        config.registries.custom.push(registry.clone());
                    }
                }
            }
            "tools" => config.tools = layer.config.tools.clone(),
            "codemode" => config.codemode = layer.config.codemode.clone(),
            "lsp" => {
                config.lsp.disabled = layer.config.lsp.disabled;
                for (lang, spec) in &layer.config.lsp.servers {
                    config.lsp.servers.insert(lang.clone(), spec.clone());
                }
            }
            _ => {}
        }
    }
}

/// Stacks the chain's `permissions` sections into one config, highest-priority
/// layer first: the top-level default verb and each scope's bare `-all` verb
/// come from the highest-priority layer that sets them, rule lists keep every
/// layer's rules in chain order so the highest-priority layer's rules match
/// first, the tool check comes from the highest-priority layer that configures
/// one, and the built-in rules sit at the deepest end.
pub(crate) fn stack_permissions(layers: &[PermissionsConfig]) -> PermissionsConfig {
    let mut merged = PermissionsConfig {
        default: None,
        paths: RuleSet::default(),
        shell: RuleSet::default(),
        checks: Vec::new(),
        tool_check: None,
    };
    for layer in layers {
        merged.default = merged.default.or(layer.default);
        merged.paths.default = merged.paths.default.or(layer.paths.default);
        merged.shell.default = merged.shell.default.or(layer.shell.default);
        merged.paths.rules.extend(layer.paths.rules.iter().cloned());
        merged.shell.rules.extend(layer.shell.rules.iter().cloned());
        merged.checks.extend(layer.checks.iter().cloned());
        if merged.tool_check.is_none() {
            merged.tool_check = layer.tool_check.clone();
        }
    }
    let builtin = PermissionsConfig::builtin();
    merged.paths.rules.extend(builtin.paths.rules);
    merged.default = merged.default.or(builtin.default);
    merged.shell.default = merged.shell.default.or(builtin.shell.default);
    merged
}

/// A section that can merge a lower-priority layer's config into itself.
trait StackLayer {
    fn stack_layer(&mut self, higher: Self);
}

impl StackLayer for DecisionsConfig {
    fn stack_layer(&mut self, higher: Self) {
        self.stack(higher);
    }
}

impl StackLayer for RankingConfig {
    fn stack_layer(&mut self, higher: Self) {
        self.stack(higher);
    }
}

impl StackLayer for ScenesConfig {
    fn stack_layer(&mut self, higher: Self) {
        self.stack(higher);
    }
}

impl StackLayer for ThemesConfig {
    fn stack_layer(&mut self, higher: Self) {
        self.stack(higher);
    }
}

/// Stacks a chain's sections into one config: each layer merges into the one
/// before it (highest-priority layer first, or from the lowest-priority end
/// when `low_first` is set).
fn stack_all<T: Default + StackLayer + Clone>(layers: &[T], low_first: bool) -> T {
    let mut merged = T::default();
    if low_first {
        for layer in layers.iter().rev() {
            merged.stack_layer(layer.clone());
        }
    } else {
        for layer in layers {
            merged.stack_layer(layer.clone());
        }
    }
    merged
}

/// Stacks the chain's `decisions` sections into one config, highest-priority
/// layer first: a decision name defined by several layers comes from the
/// highest-priority one, and a name only a lower layer defines is kept.
pub(crate) fn stack_decisions(layers: &[DecisionsConfig]) -> DecisionsConfig {
    stack_all(layers, false)
}

/// Stacks the chain's `ranking` sections into one config, highest-priority
/// layer first: the decision name comes from the highest-priority layer that
/// names one, and any layer that turns ranking off disables it.
pub(crate) fn stack_ranking(layers: &[RankingConfig]) -> RankingConfig {
    let mut merged = RankingConfig::default();
    for layer in layers {
        merged.stack(layer.clone());
    }
    merged
}

/// Stacks the chain's `scenes` sections into one config, lowest-priority
/// layer first: `default` comes from the highest layer that sets it, and each
/// scene merges field-wise per scene name so a layer can extend a scene
/// defined elsewhere without hiding it. This is the save-faithful merge for
/// [`Config::scenes`]; the runtime scene set ([`Config::load_scenes`])
/// instead resolves the chain's layers through `scene_sources`, where
/// same-level duplicates conflict.
pub(crate) fn stack_scenes(layers: &[ScenesConfig]) -> ScenesConfig {
    let mut merged = ScenesConfig::default();
    for layer in layers.iter().rev() {
        merged.stack(layer.clone());
    }
    merged
}

/// Stacks the chain's `themes` sections into one config, lowest-priority
/// layer first: each theme definition merges its color overrides key-wise
/// per name and variant so a layer can extend a theme defined elsewhere
/// without hiding it.
/// This is the save-faithful merge for [`Config::themes`]; the runtime theme
/// set ([`Config::load_themes`]) instead resolves the chain's layers through
/// `theme_sources`, where same-level duplicates conflict.
pub(crate) fn stack_themes(layers: &[ThemesConfig]) -> ThemesConfig {
    let mut merged = ThemesConfig::default();
    for layer in layers.iter().rev() {
        merged.stack(layer.clone());
    }
    merged
}

/// Merges one level's keyed sources (highest priority first): a key defined by
/// more than one source of the level is a conflict — the entry is dropped
/// entirely and a warning names every defining source.
fn merge_level_entries<'a, K, V>(
    what: &str,
    level: &str,
    label: impl Fn(&K) -> String,
    sources: impl Iterator<Item = (&'a str, &'a BTreeMap<K, V>)>,
) -> (BTreeMap<K, V>, Vec<String>)
where
    K: Ord + Clone + 'a,
    V: Clone + 'a,
{
    let mut merged: BTreeMap<K, V> = BTreeMap::new();
    let mut defined: BTreeMap<K, String> = BTreeMap::new();
    let mut conflicts: BTreeMap<K, Vec<String>> = BTreeMap::new();
    for (source, entries) in sources {
        for (key, entry) in entries {
            match defined.get(key) {
                None => {
                    defined.insert(key.clone(), source.to_string());
                    merged.insert(key.clone(), entry.clone());
                }
                Some(first) => {
                    merged.remove(key);
                    let labels = conflicts.entry(key.clone()).or_default();
                    if labels.is_empty() {
                        labels.push(first.clone());
                    }
                    labels.push(source.to_string());
                }
            }
        }
    }
    let warnings = conflicts
        .into_iter()
        .map(|(key, labels)| {
            format!(
                "{what} `{}` is defined multiple times in the {level} ({labels}); loading none of them",
                label(&key),
                labels = labels.join(", ")
            )
        })
        .collect();
    (merged, warnings)
}

/// Merges one level's scene sources (highest priority first): `default` comes
/// from the highest-priority source that sets it, and a scene name defined by
/// more than one source of the level is a conflict — the scene is dropped
/// entirely and a warning names every defining source.
pub(crate) fn merge_level(level: &str, sources: &[SceneSource]) -> (ScenesConfig, Vec<String>) {
    let default = sources
        .iter()
        .find_map(|source| source.scenes.default.clone());
    let (scenes, warnings) = merge_level_entries(
        "scene",
        level,
        |name| name.clone(),
        sources
            .iter()
            .map(|source| (source.label.as_str(), &source.scenes.scenes)),
    );
    (ScenesConfig { default, scenes }, warnings)
}

/// The display label of a config file in same-level conflict warnings: the
/// file name, prefixed with the workspace dir when it lives inside one.
pub(crate) fn source_label(path: &std::path::Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config");
    match path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|parent| parent.to_str())
    {
        Some(parent) if parent == WORKSPACE_DIR_NAME => format!("{parent}/{name}"),
        _ => name.to_string(),
    }
}

/// One kind of level-resolved set (`scenes` / `themes`): how its drop-in
/// documents load, how one level's sources merge, and how the two levels
/// combine into the runtime set.
trait LevelKind {
    type Layer;
    type Config: Default;
    type Set;
    fn load_dir(dir: &std::path::Path, local: bool) -> (Vec<Self::Layer>, Vec<String>);
    fn merge_level(level: &str, sources: &[Self::Layer]) -> (Self::Config, Vec<String>);
    fn stack(low: &mut Self::Config, high: Self::Config);
    fn set(config: Self::Config, warnings: Vec<String>) -> Self::Set;
}

struct SceneKind;

impl LevelKind for SceneKind {
    type Layer = SceneSource;
    type Config = ScenesConfig;
    type Set = SceneSet;
    fn load_dir(dir: &std::path::Path, local: bool) -> (Vec<SceneSource>, Vec<String>) {
        load_scene_dir_in(dir, local)
    }
    fn merge_level(level: &str, sources: &[SceneSource]) -> (ScenesConfig, Vec<String>) {
        merge_level(level, sources)
    }
    fn stack(low: &mut ScenesConfig, high: ScenesConfig) {
        low.stack(high);
    }
    fn set(scenes: ScenesConfig, warnings: Vec<String>) -> SceneSet {
        SceneSet { scenes, warnings }
    }
}

struct ThemeKind;

impl LevelKind for ThemeKind {
    type Layer = ThemeSource;
    type Config = ThemesConfig;
    type Set = ThemeSet;
    fn load_dir(dir: &std::path::Path, local: bool) -> (Vec<ThemeSource>, Vec<String>) {
        load_theme_dir_in(dir, local)
    }
    fn merge_level(level: &str, sources: &[ThemeSource]) -> (ThemesConfig, Vec<String>) {
        merge_theme_level(level, sources)
    }
    fn stack(low: &mut ThemesConfig, high: ThemesConfig) {
        low.stack(high);
    }
    fn set(themes: ThemesConfig, warnings: Vec<String>) -> ThemeSet {
        ThemeSet { themes, warnings }
    }
}

/// Merges the two levels into the runtime set: the global config layer plus
/// the global drop-ins form the global level, the local config layers plus the
/// workspace drop-ins form the local level, and the local level then overrides
/// the global one entry-wise.
fn set_from_levels<K: LevelKind>(
    global_layer: Option<K::Layer>,
    local_layers: Vec<K::Layer>,
    global_dir: &std::path::Path,
    dropin_dirs: &[PathBuf],
) -> K::Set {
    let mut global_sources = Vec::new();
    if let Some(layer) = global_layer {
        global_sources.push(layer);
    }
    let (dir_sources, mut warnings) = K::load_dir(global_dir, false);
    global_sources.extend(dir_sources);
    let mut local_sources = local_layers;
    for dir in dropin_dirs {
        let (dir_sources, dir_warnings) = K::load_dir(dir, true);
        local_sources.extend(dir_sources);
        warnings.extend(dir_warnings);
    }
    let (mut merged, global_warnings) = K::merge_level("global config", &global_sources);
    warnings.extend(global_warnings);
    let (local, local_warnings) = K::merge_level("local config", &local_sources);
    warnings.extend(local_warnings);
    K::stack(&mut merged, local);
    K::set(merged, warnings)
}

/// Merges the two levels into the runtime scene set: the global config layer
/// plus the global drop-ins form the global level, the local config layers
/// plus the workspace drop-ins form the local level, and the local level
/// then overrides the global one field-wise per scene name.
pub(crate) fn scene_set_from_levels(
    global_layer: Option<SceneSource>,
    local_layers: Vec<SceneSource>,
    global_dir: &std::path::Path,
    dropin_dirs: &[PathBuf],
) -> SceneSet {
    set_from_levels::<SceneKind>(global_layer, local_layers, global_dir, dropin_dirs)
}

/// Merges one level's theme sources (highest priority first): a theme
/// definition (a name, plus its optional variant) defined by more than one
/// source of the level is a conflict — the definition is dropped entirely
/// and a warning names every defining source.
pub(crate) fn merge_theme_level(
    level: &str,
    sources: &[ThemeSource],
) -> (ThemesConfig, Vec<String>) {
    let (themes, warnings) = merge_level_entries(
        "theme",
        level,
        theme_key_label,
        sources
            .iter()
            .map(|source| (source.label.as_str(), &source.themes.themes)),
    );
    (ThemesConfig { themes }, warnings)
}

/// The display form of a theme definition key: `name`, or `name:variant`
/// when the definition targets one variant.
pub(crate) fn theme_key_label(key: &(String, Option<String>)) -> String {
    match &key.1 {
        Some(variant) => format!("{}:{variant}", key.0),
        None => key.0.clone(),
    }
}

/// Merges the two levels into the runtime theme set: the global config layer
/// plus the global drop-ins form the global level, the local config layers
/// plus the workspace drop-ins form the local level, and the local level
/// then overrides the global one key-wise per name and variant.
pub(crate) fn theme_set_from_levels(
    global_layer: Option<ThemeSource>,
    local_layers: Vec<ThemeSource>,
    global_dir: &std::path::Path,
    dropin_dirs: &[PathBuf],
) -> ThemeSet {
    set_from_levels::<ThemeKind>(global_layer, local_layers, global_dir, dropin_dirs)
}

#[cfg(test)]
mod tests;
