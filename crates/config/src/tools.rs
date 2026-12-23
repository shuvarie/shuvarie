//! Tool-related config: context budgets, shell, tools, codemode, stdio
//! tools, MCP servers, web search, and registries.

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::*;

/// Context-window management: bounds the input tokens sent to the LLM. The
/// budget drives two layers — a per-call mechanical trim (forecast-driven,
/// cheap and recoverable) and the LLM prompt compaction, which triggers only
/// on measured usage: the last completed request's real input cost leaving less
/// than the reserve free, where the reserve follows the model's window unless
/// `reserved` names one. A genuine overflow that slips past the trigger is
/// still caught reactively when the provider rejects the request.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextConfig {
    /// Stored inverted in the file as `disabled #true`; defaults to enabled.
    pub disabled: bool,

    /// Tokens reserved for the model's reply and a safety buffer. The input
    /// budget is `context_length - reserved`; prompt compaction triggers once
    /// the measured input cost leaves less than it free.
    pub reserved: u64,

    /// Tokens kept verbatim as the "tail" when trimming older messages (both
    /// the in-run hook trim and compaction's cut point use this budget).
    pub keep_recent_tokens: u64,

    /// Maximum chars of a tool result's text sent to the model. Larger outputs
    /// are truncated with a marker hinting the model to read ranges. `0`
    /// disables the cap.
    pub tool_output_max_chars: usize,

    /// Where a compaction keeps the conversation a checkpoint replaces, before
    /// pointing the checkpoint at it. Unset uses the platform data directory
    /// (`$XDG_DATA_HOME/shuvarie`), under which the spill's own `compaction/`
    /// subdirectory is created: setting this to `/mnt/big` puts regions in
    /// `/mnt/big/compaction/<session>/`.
    ///
    /// It is a setting rather than a constant so the spill can live on another
    /// volume, and so a test that compacts does not write into a real user's
    /// data directory.
    pub transcript_dir: Option<String>,

    /// Whether the output of tool calls that are no longer part of the recent
    /// working set is replaced, in the request only, by a one-line skeleton naming
    /// what ran. The call itself stays, so the model knows what it already tried
    /// and can run it again; stored history, the pane and a later compaction all
    /// keep the full text.
    pub prune_tool_results: bool,

    /// Maximum bytes of a tool result's text sent to the model. Applies on
    /// top of `tool_output_max_chars` (whichever caps first). `0` disables.
    pub tool_output_max_bytes: usize,

    /// Default context length used when the catalog has no entry for the
    /// active model.
    pub fallback_context_length: u64,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            disabled: false,
            reserved: 0,
            keep_recent_tokens: 0,
            tool_output_max_chars: 16_000,
            prune_tool_results: true,
            transcript_dir: None,
            tool_output_max_bytes: 50_000,
            fallback_context_length: 128_000,
        }
    }
}

/// The shell `run_shell` executes through. `path` accepts an absolute or
/// relative executable path, or a bare command name looked up in `PATH`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ShellConfig {
    pub path: Option<String>,
}

/// Agent tools. `web-search` is on by default through the built-in DuckDuckGo
/// Lite backend; a `web-search` block overrides that endpoint, and a
/// `disabled #true` inside it turns the tool off.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolsConfig {
    /// `tools { web-search { … } }` — overrides the built-in web search
    /// backend. `None` (section absent) keeps the built-in DuckDuckGo Lite
    /// default; `Some` with `disabled` set registers no tool.
    pub web_search: Option<WebSearchConfig>,

    /// `tools { tool name="…" { … } }` — user-defined one-shot subprocess
    /// tools: every call spawns a fresh process running the templated `cmd`.
    /// Names must be unique, may not start with `mcp__` (reserved for MCP
    /// tools), and may not shadow a built-in tool (enforced where tools are
    /// registered).
    pub tools: BTreeMap<String, StdioToolConfig>,

    /// `tools { mcp { … } }` — MCP servers providing tools over the stdio or
    /// streamable-HTTP transport. Empty registers none.
    pub mcp: McpConfig,
}

/// The per-call timeout of a `tool` when `timeout` is omitted, in seconds.
pub const TOOL_DEFAULT_TIMEOUT_SECS: u64 = 30;

/// The default inline budget of the `codemode` catalog, in estimated tokens.
pub const CODEMODE_DEFAULT_INLINE_BUDGET: usize = 3000;

/// How `codemode` presents the roster to the model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CodemodeMode {
    /// Tools stay in the model's roster and are described as scriptable, so the
    /// model picks between a script and a direct call.
    Declared,
    /// The roster's own built-in tools stay callable directly; stdio and MCP
    /// tools are reachable only through a script. This is the split that pays
    /// for itself: the builtins are few and stable, while a connected MCP server
    /// or a pile of configured subprocess tools is where the catalog bloats.
    #[default]
    DeclareBuiltin,
    /// Tools are hidden from the model and reachable only through a script.
    Only,
}

impl CodemodeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::DeclareBuiltin => "declare-builtin",
            Self::Only => "only",
        }
    }

    /// Every mode, in the order the TUI's `/codemode` overlay cycles through
    /// them: most permissive first, ending at the one that hides everything.
    pub const ALL: [CodemodeMode; 3] = [
        CodemodeMode::Declared,
        CodemodeMode::DeclareBuiltin,
        CodemodeMode::Only,
    ];

    /// The next mode in [`Self::ALL`], wrapping back to the first.
    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|mode| *mode == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
}

/// How the feature is switched on.
///
/// Written as a `disabled` node in the file, which is why the default is the
/// `On` variant: an absent node means the tool is offered, and the file only
/// says something when the user wants less. A plain bool could not express the
/// useful middle: `codemode` costs context (a catalog in the tool's description)
/// and only pays that back when there is something worth scripting, so `auto`
/// remains available as an opt-in for exactly the turns where a configured
/// source gives it a job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CodemodeEnabled {
    /// Offered on every turn, configured sources or not. The default: the tool
    /// appears without the user having to ask for it.
    #[default]
    On,
    /// Offered only when the turn's roster has tools from configuration: a
    /// configured `tool` subprocess entry, or a connected MCP server's tools.
    /// A turn with neither keeps the plain roster, so `auto` pays nothing for a
    /// feature it has nothing to script.
    Auto,
    /// Never offered.
    Off,
}

impl CodemodeEnabled {
    /// The word a person reads, for the `/codemode` overlay. There is no
    /// `as_str` counterpart on purpose: the file spells the two absolute values
    /// as KDL booleans (`#true` / `#false`), not strings, so a single "spelling"
    /// helper could only be wrong for one of its callers.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    /// Every value, in the order the `/codemode` overlay cycles through them:
    /// the default first.
    pub const ALL: [CodemodeEnabled; 3] = [Self::On, Self::Auto, Self::Off];

    /// The next value in [`Self::ALL`], wrapping back to the first.
    pub fn next(self) -> Self {
        let index = Self::ALL
            .iter()
            .position(|value| *value == self)
            .unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
}

/// `codemode { … }`: the scripting tool's own configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct CodemodeConfig {
    /// `disabled #true | #false | "auto"`. Absent by default, which leaves the
    /// tool offered — the file only has to say something when the user wants it
    /// off, or wants `auto`'s narrower gate.
    pub enabled: CodemodeEnabled,

    /// `mode "declared" | "declare-builtin" | "only"`.
    pub mode: CodemodeMode,

    /// Estimated tokens of inlined tool declarations. Whatever does not fit is
    /// still callable and listed by name, reachable through `describe_tool`.
    pub inline_budget: usize,

    /// `timeout-ms`: wall-clock budget for one script. `0` is none, which
    /// leaves only `max-operations` between a script and a runaway loop.
    pub timeout_ms: u64,

    /// `max-operations`: Rhai operations per script. `0` is unlimited.
    pub max_operations: u64,

    /// `max-tool-calls`: nested calls per script. `0` is unlimited.
    pub max_tool_calls: usize,

    /// `store #true`: whether `store(key, value)` / `load(key)` exist.
    pub store: bool,

    /// `tools { … }`: the tools a *script* may not orchestrate. The model may
    /// still call them directly.
    pub tools: SceneToolsConfig,
}

impl Default for CodemodeConfig {
    fn default() -> Self {
        Self {
            enabled: CodemodeEnabled::default(),
            mode: CodemodeMode::default(),
            inline_budget: CODEMODE_DEFAULT_INLINE_BUDGET,
            timeout_ms: 0,
            max_operations: 0,
            max_tool_calls: 0,
            store: true,
            tools: SceneToolsConfig::default(),
        }
    }
}

impl CodemodeConfig {
    /// Whether the tool is offered on a turn whose roster does or does not carry
    /// configured tools (`has_configured_tools`: a stdio `tool` entry or a
    /// connected MCP server's tool). Only [`CodemodeEnabled::Auto`] reads it.
    ///
    /// The gate is evaluated against what the *config* declares, not against what
    /// a scene later pruned from the roster, so one scene cannot silently flip a
    /// setting whose value the user wrote down.
    pub fn is_enabled(&self, has_configured_tools: bool) -> bool {
        match self.enabled {
            CodemodeEnabled::Auto => has_configured_tools,
            CodemodeEnabled::On => true,
            CodemodeEnabled::Off => false,
        }
    }

    /// Whether the feature can be offered on *any* turn. Decided once per config
    /// rather than once per roster, so it answers for the things that cannot see
    /// a turn: the built-in reference skill's inclusion. Only `disabled #true`
    /// rules the feature out entirely.
    pub fn is_possible(&self) -> bool {
        self.enabled != CodemodeEnabled::Off
    }
}

/// A user-defined tool: one templated command line, the declared params
/// forming the tool's JSON input schema, and the child-process environment.
/// Each call spawns a fresh process; nothing is kept alive between calls.
#[derive(Debug, Clone, PartialEq)]
pub struct StdioToolConfig {
    /// The model-facing description; `None` lets the tool supply a fallback.
    pub description: Option<String>,

    /// Full argv. Elements may reference declared params with `{{param}}`
    /// templates; every reference must name a declared param (validated at
    /// parse time). Text that is not a valid `{{name}}` stays literal.
    pub cmd: Vec<String>,

    /// `input "json"` — pipe the resolved args object to the child's stdin
    /// as JSON in addition to the templated argv.
    pub input: Option<ToolInputKind>,

    /// Per-call timeout in seconds; `0` is rejected at parse time.
    pub timeout_secs: u64,

    /// Param name → schema. Drives the tool's JSON input schema and the
    /// `{{param}}` templates in `cmd`.
    pub params: BTreeMap<String, ToolParam>,

    /// The child-process environment.
    pub envs: EnvsConfig,
}

impl Default for StdioToolConfig {
    fn default() -> Self {
        Self {
            description: None,
            cmd: Vec::new(),
            input: None,
            timeout_secs: TOOL_DEFAULT_TIMEOUT_SECS,
            params: BTreeMap::new(),
            envs: EnvsConfig::default(),
        }
    }
}

/// How extra call input reaches a `tool`'s child process beyond the templated
/// argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolInputKind {
    /// Pipe the resolved args object to the child's stdin as JSON.
    Json,
}

impl ToolInputKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Json => "json",
        }
    }
}

/// One declared `tool` parameter: its JSON-schema `type` plus optionality.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolParam {
    pub kind: ToolParamKind,
    /// Required params are listed in the schema's `required` array; others
    /// may be omitted by the model.
    pub required: bool,
    pub description: Option<String>,
}

/// The JSON-schema type of a declared `tool` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolParamKind {
    String,
    Integer,
    Number,
    Boolean,
}

impl ToolParamKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
        }
    }
}

/// The environment a spawned process (`tool`, MCP stdio server) runs with:
/// `inherit` selects whether the parent's environment is passed through, and
/// `entries` adds overrides and additions on top. Values may carry `$VAR` /
/// `${VAR}` placeholders resolved from the environment when the process is
/// spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvsConfig {
    pub inherit: bool,
    pub entries: BTreeMap<String, String>,
}

impl Default for EnvsConfig {
    fn default() -> Self {
        Self {
            inherit: true,
            entries: BTreeMap::new(),
        }
    }
}

impl EnvsConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// `tools { mcp { … } }`: MCP servers. Server names are unique across both
/// transports because the generated tool names are `mcp__<server>__<tool>`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpConfig {
    /// `stdio name="…" { command …; args …; envs … }` servers.
    pub stdio: BTreeMap<String, McpStdioConfig>,

    /// `http name="…" { url …; headers … }` servers (streamable HTTP).
    pub http: BTreeMap<String, McpHttpConfig>,
}

/// Which transport reaches a configured MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransport {
    /// Spawned as a child process (`stdio name="…"`).
    Stdio,
    /// Reached over streamable HTTP (`http name="…"`).
    Http,
}

impl McpTransport {
    /// The name this transport is written under in the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

impl McpConfig {
    pub fn is_empty(&self) -> bool {
        self.stdio.is_empty() && self.http.is_empty()
    }

    /// How many servers are configured, across both transports.
    pub fn len(&self) -> usize {
        self.stdio.len() + self.http.len()
    }

    /// Whether a server called `name` is configured on either transport.
    pub fn contains(&self, name: &str) -> bool {
        self.transport_of(name).is_some()
    }

    /// The transport a server called `name` uses, if one is configured.
    pub fn transport_of(&self, name: &str) -> Option<McpTransport> {
        if self.stdio.contains_key(name) {
            Some(McpTransport::Stdio)
        } else if self.http.contains_key(name) {
            Some(McpTransport::Http)
        } else {
            None
        }
    }

    /// Adds (or replaces) a `stdio` server, returning the entry it replaced.
    /// Replacing an `http` server takes [`Self::remove`] first: the two maps
    /// share one name space, so a name may only exist once.
    pub fn insert_stdio(
        &mut self,
        name: impl Into<String>,
        server: McpStdioConfig,
    ) -> Option<McpStdioConfig> {
        self.stdio.insert(name.into(), server)
    }

    /// Removes the server called `name` from either transport, reporting which
    /// one it came from (`None` when no such server is configured).
    pub fn remove(&mut self, name: &str) -> Option<McpTransport> {
        if self.stdio.remove(name).is_some() {
            Some(McpTransport::Stdio)
        } else if self.http.remove(name).is_some() {
            Some(McpTransport::Http)
        } else {
            None
        }
    }

    /// Every configured server as `(name, transport)`, sorted by name.
    pub fn servers(&self) -> Vec<(&str, McpTransport)> {
        let mut servers: Vec<(&str, McpTransport)> = self
            .stdio
            .keys()
            .map(|name| (name.as_str(), McpTransport::Stdio))
            .chain(
                self.http
                    .keys()
                    .map(|name| (name.as_str(), McpTransport::Http)),
            )
            .collect();
        servers.sort_by_key(|(name, _)| *name);
        servers
    }
}

/// Whether `name` is a valid MCP server name (`[A-Za-z0-9_-]+`). The generated
/// tool names are `mcp__<server>__<tool>`, so the charset stays identifier-safe
/// for every provider.
pub fn valid_mcp_server_name(name: &str) -> bool {
    config_kdl::valid_name(name)
}

/// Whether `name` is a valid environment variable name
/// (`[A-Za-z_][A-Za-z0-9_]*`), as `envs { env "NAME" "…" }` requires.
pub fn valid_env_var_name(name: &str) -> bool {
    config_kdl::valid_env_name(name)
}

/// An MCP server spawned as a child process (the `stdio` transport).
#[derive(Debug, Clone, PartialEq)]
pub struct McpStdioConfig {
    /// The executable; not templated.
    pub command: String,
    /// Static argv elements passed after the command; not templated.
    pub args: Vec<String>,
    pub envs: EnvsConfig,
}

/// An MCP server reached over streamable HTTP.
#[derive(Debug, Clone, PartialEq)]
pub struct McpHttpConfig {
    /// Must start with `http://` or `https://`.
    pub url: String,
    /// Sent with every request. Values may carry `$VAR` / `${VAR}` resolved
    /// from the environment when the client is built.
    pub headers: BTreeMap<String, String>,
}

impl ToolsConfig {
    /// The web search backend to register: the user-configured one unless it
    /// is disabled, otherwise the built-in DuckDuckGo Lite default.
    pub fn effective_web_search(&self) -> Option<WebSearchConfig> {
        match &self.web_search {
            Some(cfg) => (!cfg.disabled).then(|| cfg.clone()),
            None => Some(WebSearchConfig::default()),
        }
    }
}

/// The endpoint of the built-in web search backend: DuckDuckGo Lite, a
/// JavaScript-free results page read with the `to_markdown` response kind.
pub const DUCKDUCKGO_LITE_URL: &str = "https://lite.duckduckgo.com/lite/";

/// A web search backend: one endpoint plus how to send the query (`params`)
/// and how to read the response (`kind`). Defaults to the built-in DuckDuckGo
/// Lite backend.
#[derive(Debug, Clone, PartialEq)]
pub struct WebSearchConfig {
    /// Stored as `disabled #true`; omitted = enabled (the default).
    pub disabled: bool,

    /// The search endpoint. Must start with `http://` or `https://`.
    pub url: String,

    /// How to read the response: structured JSON results or fetch-and-convert
    /// to markdown.
    pub kind: WebSearchKind,

    /// Request headers sent with every call. Values may carry `$VAR` /
    /// `${VAR}` placeholders resolved from the environment at tool build time.
    pub headers: BTreeMap<String, String>,

    /// How the query reaches the endpoint.
    pub params: WebSearchParams,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            disabled: false,
            url: DUCKDUCKGO_LITE_URL.to_string(),
            kind: WebSearchKind::ToMarkdown,
            headers: BTreeMap::new(),
            params: WebSearchParams::default_for(WebSearchKind::ToMarkdown),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSearchKind {
    /// JSON search API: the response body is `{"results":[{title,url,content}]}`.
    Ollama,
    /// Fetch the URL and convert the response body to markdown.
    ToMarkdown,
}

impl WebSearchKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::ToMarkdown => "to_markdown",
        }
    }
}

/// How the search query is sent to the endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct WebSearchParams {
    /// `body-json` = POST a JSON body, `query` = GET with URL query parameters.
    pub kind: WebSearchParamKind,

    /// Tool argument name → remote parameter name (`query as="q"`).
    pub map: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSearchParamKind {
    BodyJson,
    Query,
}

impl WebSearchParamKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BodyJson => "body-json",
            Self::Query => "query",
        }
    }

    /// The transport matching the endpoint's backend when `params` is omitted.
    pub fn default_for(kind: WebSearchKind) -> Self {
        match kind {
            WebSearchKind::Ollama => Self::BodyJson,
            WebSearchKind::ToMarkdown => Self::Query,
        }
    }
}

impl WebSearchParams {
    /// The params matching the endpoint's backend when `params` is omitted.
    pub fn default_for(kind: WebSearchKind) -> Self {
        let remote = match kind {
            WebSearchKind::Ollama => "query",
            WebSearchKind::ToMarkdown => "q",
        };
        Self {
            kind: WebSearchParamKind::default_for(kind),
            map: BTreeMap::from([("query".to_string(), remote.to_string())]),
        }
    }
}

/// Registry sources for provider/model catalogs. `selune` is the built-in
/// registry; `registry { … }` nodes define user-added sources, kept in file
/// order; other names reserve flag-only entries (as before custom registries
/// existed) and are preserved verbatim on rewrite.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RegistriesConfig {
    /// Flag entries keyed by name: the built-in `selune` registry plus
    /// reserved names declared without a `registry` block, preserved on
    /// rewrite.
    pub entries: BTreeMap<String, RegistryEntry>,

    /// The user-defined registries, in file order.
    pub custom: Vec<CustomRegistry>,
}

/// A user-defined registry (`registries { registry { … } }`): an offline
/// snapshot and/or a remote source. The remote source is fetched only when
/// the online registry is initiated (or at startup with `remote-first`);
/// the offline snapshot, when set, needs no fetch.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CustomRegistry {
    /// The unique registry id and display name (`name "My registry"`).
    pub name: String,

    /// The remote source (`url "https://…"`), fetched only when the online
    /// registry is initiated, or at startup with `remote-first`.
    pub url: Option<String>,

    /// The offline snapshot (`path "…"`), read when the registry is first
    /// used — no fetch required.
    pub path: Option<PathBuf>,

    /// Headers sent with the remote fetch, in file order. Values may embed
    /// `$ENV_VAR` references, expanded when the fetch runs.
    pub headers: Vec<(String, String)>,

    /// Stored inverted in the file as `disabled #true`; omitted = enabled.
    pub disabled: bool,

    /// Fetch `url` at startup instead of waiting for manual initiation.
    pub remote_first: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegistryEntry {
    /// Stored inverted in the file as `disabled #true`; omitted = enabled.
    pub disabled: bool,

    /// Prefer the remote (hosted) catalog over the embedded offline one.
    pub remote_first: bool,
}

impl RegistryEntry {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl RegistriesConfig {
    /// The entry for a registry name; unknown names get defaults.
    pub fn entry(&self, name: &str) -> RegistryEntry {
        self.entries.get(name).copied().unwrap_or_default()
    }

    /// The built-in registry's entry.
    pub fn selune(&self) -> RegistryEntry {
        self.entry("selune")
    }

    /// The custom registry with the given name, when one is defined.
    pub fn custom_named(&self, name: &str) -> Option<&CustomRegistry> {
        self.custom.iter().find(|registry| registry.name == name)
    }
}

#[cfg(test)]
mod tests;
