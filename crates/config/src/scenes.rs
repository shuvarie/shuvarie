//! `scenes { … }` — named scenes: per-scene system prompts, injected
//! wrapper prompts, and the tool roster.

use std::collections::BTreeMap;

use super::*;

/// `scenes { … }` — the named scenes: per-scene system prompts, injected
/// wrapper prompts, and the tool roster. The built-in default scene is code,
/// not config; this section only defines named scenes on top of it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScenesConfig {
    /// The scene for new sessions (`default "Plan"`). `None` keeps the
    /// built-in default scene.
    pub default: Option<String>,

    /// The defined scenes, keyed by name.
    pub scenes: BTreeMap<String, SceneConfig>,
}

impl ScenesConfig {
    /// Parses a standalone `scenes` document (the same format as the config
    /// section, as used by `scene.d` drop-ins). Top-level `scenes` nodes
    /// stack field-wise; same-level conflicts are only decided across
    /// sources, by [`Config::load_scenes`].
    pub fn from_kdl(contents: &str) -> crate::Result<Self> {
        let mut scenes = Self::default();
        for source in crate::config_kdl::scenes_from_document(contents)? {
            scenes.stack(source);
        }
        Ok(scenes)
    }

    /// Stacks `higher` over `self`: `default` comes from the highest layer
    /// that sets it, and each scene merges field-wise per scene name so a
    /// layer can extend a scene defined elsewhere without hiding it.
    pub fn stack(&mut self, higher: ScenesConfig) {
        if higher.default.is_some() {
            self.default = higher.default;
        }
        for (name, scene) in higher.scenes {
            match self.scenes.get_mut(&name) {
                Some(lower) => lower.merge(scene),
                None => {
                    self.scenes.insert(name, scene);
                }
            }
        }
    }

    /// The scene with the given name.
    pub fn scene(&self, name: &str) -> Option<&SceneConfig> {
        self.scenes.get(name)
    }
}

/// One config source's `scenes` section, with the display label used in
/// same-level conflict warnings.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SceneSource {
    /// Display label: `shuvarie.kdl`, `.shuvarie/config.kdl`, `config.kdl`,
    /// or `scene.d/<file>`.
    pub label: String,

    pub scenes: ScenesConfig,

    /// Whether the source belongs to the workspace (local) level; `false` is
    /// the global config's layer. Levels decide override order and same-level
    /// conflicts, so the flag is recorded at load time — deriving it from the
    /// chain position would misclassify a local layer as the global one when
    /// the global config file does not exist.
    pub local: bool,
}

/// The runtime scene set [`Config::load_scenes`] builds: the merged scene
/// config plus one warning per same-level conflict (a scene name defined by
/// more than one source of the same level loads neither copy).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SceneSet {
    pub scenes: ScenesConfig,

    pub warnings: Vec<String>,
}

/// One named scene.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SceneConfig {
    /// Free-text shown in the scene picker.
    pub description: Option<String>,

    /// Per-worker overrides.
    pub subagents: SubagentsConfig,

    /// How this scene ranks the `question` tool's options (see
    /// [`RankingConfig`]): a scene that names a decision ranks with it, and a
    /// scene that is `disabled` leaves the options as asked.
    pub ranking: RankingConfig,

    /// System-prompt pieces injected around the conversation.
    pub system_prompts: SystemPromptsConfig,

    /// Reserved for the per-provider thinking toggle (not wired yet).
    pub thinking: Option<bool>,

    /// Tool availability inside the scene.
    pub tools: SceneToolsConfig,

    /// How many tool calls the agent may run concurrently within one
    /// assistant message (`tool-concurrency N`); `None` inherits the lower
    /// layer, and the unset default is parallel (`5`). `0` and `1` mean
    /// sequential.
    pub tool_concurrency: Option<usize>,
}

impl SceneConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn merge(&mut self, higher: SceneConfig) {
        if higher.description.is_some() {
            self.description = higher.description;
        }
        if higher.thinking.is_some() {
            self.thinking = higher.thinking;
        }
        if higher.tool_concurrency.is_some() {
            self.tool_concurrency = higher.tool_concurrency;
        }
        self.ranking.stack(higher.ranking);
        self.subagents.merge(higher.subagents);
        self.system_prompts.merge(higher.system_prompts);
        self.tools.merge(higher.tools);
    }
}

/// `subagents { … }` inside a scene: the subagent kill switch plus named
/// worker entries.
///
/// `disabled #true` removes the main agent's `subagent` tool, so the scene
/// spawns nothing. Spawning is otherwise generic — one `subagent` tool whose
/// brief the main agent writes, for any purpose — so the per-worker entries
/// keyed by name are what a `worker "<name>"` shell check resolves against.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubagentsConfig {
    pub disabled: bool,
    pub workers: BTreeMap<String, SubagentConfig>,
}

impl SubagentsConfig {
    pub(crate) fn is_default(&self) -> bool {
        !self.disabled && self.workers.is_empty()
    }

    fn merge(&mut self, higher: SubagentsConfig) {
        self.disabled |= higher.disabled;
        for (name, worker) in higher.workers {
            self.workers.entry(name).or_default().merge(worker);
        }
    }
}

/// One `subagents { <name> { … } }` entry: a named worker definition. A
/// `worker "<name>"` shell check asks it (with its `prelude` as the check's
/// system prompt and no tools), and `disabled #true` drops it from that
/// roster.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubagentConfig {
    pub disabled: bool,

    /// The worker's description (kept for config compatibility; a `worker`
    /// check asks by name).
    pub description: Option<String>,

    /// The worker's tool set (`toolset "read"`): `read` (inspection tools),
    /// `command` (`run_shell`), `edit` (file modification), or `none` (no
    /// tools). A `worker` check always runs with no tools and warns when its
    /// entry asks for tools.
    pub toolset: Option<SubagentToolset>,

    /// Reserved for the per-provider thinking toggle (not wired yet).
    pub thinking: Option<bool>,

    pub system_prompts: SystemPromptsConfig,

    pub tools: SceneToolsConfig,
}

impl SubagentConfig {
    fn merge(&mut self, higher: SubagentConfig) {
        self.disabled |= higher.disabled;
        if higher.description.is_some() {
            self.description = higher.description;
        }
        if higher.toolset.is_some() {
            self.toolset = higher.toolset;
        }
        if higher.thinking.is_some() {
            self.thinking = higher.thinking;
        }
        self.system_prompts.merge(higher.system_prompts);
        self.tools.merge(higher.tools);
    }
}

/// The built-in tool set a worker runs with (`toolset "…"`): what the
/// worker can do before the scene's per-tool gating applies on top. Extra
/// workers without an explicit `toolset` materialize with [`Self::Read`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SubagentToolset {
    /// No tools: the worker reasons and reports from the task text alone.
    None,
    /// Default: the inspection roster (`read_file`, `grep`, `lsp`, …).
    #[default]
    Read,
    /// The command runner (`run_shell`).
    Command,
    /// The file-modification roster (`apply_patch`, `edit_file`, …).
    Edit,
}

impl SubagentToolset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Read => "read",
            Self::Command => "command",
            Self::Edit => "edit",
        }
    }
}

/// `system-prompts { … }`: the scene's system-prompt pieces. `prelude`
/// replaces the built-in agent preamble, `interlude` is injected at a
/// mid-session scene switch, and the `before-each`/`after-each` hooks wrap
/// every user prompt / assistant reply / turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SystemPromptsConfig {
    pub prelude: Option<String>,
    pub interlude: Option<String>,
    pub before_each: Option<Hooks>,
    pub after_each: Option<Hooks>,
}

impl SystemPromptsConfig {
    pub(crate) fn is_default(&self) -> bool {
        self.prelude.is_none()
            && self.interlude.is_none()
            && self.before_each.is_none()
            && self.after_each.is_none()
    }

    fn merge(&mut self, higher: SystemPromptsConfig) {
        if higher.prelude.is_some() {
            self.prelude = higher.prelude;
        }
        if higher.interlude.is_some() {
            self.interlude = higher.interlude;
        }
        match (self.before_each.as_mut(), higher.before_each) {
            (Some(lower), Some(higher)) => lower.merge(higher),
            (None, higher) => self.before_each = higher,
            _ => {}
        }
        match (self.after_each.as_mut(), higher.after_each) {
            (Some(lower), Some(higher)) => lower.merge(higher),
            (None, higher) => self.after_each = higher,
            _ => {}
        }
    }
}

/// `before-each` / `after-each` hook texts: a system message around each user
/// prompt, each assistant reply, or each turn as a whole.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hooks {
    pub user_prompt: Option<String>,
    pub assistant_prompt: Option<String>,
    pub turn: Option<String>,
}

impl Hooks {
    pub(crate) fn is_default(&self) -> bool {
        self.user_prompt.is_none() && self.assistant_prompt.is_none() && self.turn.is_none()
    }

    fn merge(&mut self, higher: Hooks) {
        if higher.user_prompt.is_some() {
            self.user_prompt = higher.user_prompt;
        }
        if higher.assistant_prompt.is_some() {
            self.assistant_prompt = higher.assistant_prompt;
        }
        if higher.turn.is_some() {
            self.turn = higher.turn;
        }
    }
}

/// `tools { … }` inside a scene: an at-most-one `-all` verb plus per-tool
/// overrides.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SceneToolsConfig {
    /// `enable-all` / `ask-all` / `disable-all`; `None` keeps the built-in
    /// behavior (everything enabled, gated by the global permissions).
    pub verb: Option<SceneToolVerb>,

    /// Overrides keyed by tool name.
    pub tools: BTreeMap<String, ToolOverride>,
}

impl SceneToolsConfig {
    pub(crate) fn is_default(&self) -> bool {
        self.verb.is_none() && self.tools.is_empty()
    }

    fn merge(&mut self, higher: SceneToolsConfig) {
        if higher.verb.is_some() {
            self.verb = higher.verb;
        }
        for (name, tool) in higher.tools {
            match self.tools.get_mut(&name) {
                Some(lower) => lower.merge(tool),
                None => {
                    self.tools.insert(name, tool);
                }
            }
        }
    }
}

/// The scene-wide tool verb: `enable-all` (everything enabled), `ask-all`
/// (everything asks), or `disable-all` (only explicitly re-enabled tools).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneToolVerb {
    EnableAll,
    AskAll,
    DisableAll,
}

impl SceneToolVerb {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EnableAll => "enable-all",
            Self::AskAll => "ask-all",
            Self::DisableAll => "disable-all",
        }
    }
}

/// One `tool "name" { … }` override: drop the tool from the roster and/or
/// force an ask verdict for it. Both fields are three-valued so an omitted
/// field means "not specified by this entry" (layer merging keeps the lower
/// layer's value).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOverride {
    /// `None` = unspecified, `Some(true)` = disabled (`disabled #true` in
    /// config), `Some(false)` = explicitly enabled (re-enabling a tool under
    /// `disable-all`; spelled `enabled #true` or `disabled #false` in
    /// config).
    pub disabled: Option<bool>,

    /// `None` = unspecified, `Some(true)` = the tool always asks first.
    pub ask: Option<bool>,
}

impl ToolOverride {
    fn merge(&mut self, higher: ToolOverride) {
        if higher.disabled.is_some() {
            self.disabled = higher.disabled;
        }
        if higher.ask.is_some() {
            self.ask = higher.ask;
        }
    }
}

#[cfg(test)]
mod tests;
