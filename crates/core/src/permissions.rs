use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use regex::Regex;
use shuvarie_config::{
    Mode, PathRule as PathRuleConfig, PermissionsConfig, ShellPatternKind,
    ShellRule as ShellRuleConfig, Verb,
};
use tokio::sync::{mpsc, oneshot};

/// Hidden components at the top of the workspace that stay exempt from the
/// `except-hidden` filter: agent-owned skill dirs and the app's data dir.
const HIDDEN_ROOT_EXEMPT: [&str; 2] = [".agents", shuvarie_config::WORKSPACE_DIR_NAME];

/// Canonicalizes a read path under `root` (symlinks resolved). The permission
/// engine, not this function, decides whether the path may be read.
pub(crate) fn resolve_read_at(root: &Path, path: &str) -> Result<PathBuf, String> {
    let joined = root.join(shuvarie_config::expand_tilde(path));
    joined.canonicalize().map_err(|e| format!("{path}: {e}"))
}

/// Canonicalizes a write path under `root`, supporting targets that do not
/// exist yet (the closest existing ancestor is canonicalized, missing
/// components appended). The permission engine decides whether the target may
/// be written.
pub(crate) fn resolve_write_at(root: &Path, path: &str) -> Result<PathBuf, String> {
    resolve_write_in_at(root, path, dirs::home_dir().as_deref())
}

/// [`resolve_write_at`] with an explicit home directory, for tests.
pub(crate) fn resolve_write_in_at(
    root: &Path,
    path: &str,
    home: Option<&std::path::Path>,
) -> Result<PathBuf, String> {
    let joined = root.join(shuvarie_config::expand_tilde_in(path, home));
    if joined.exists() {
        return joined.canonicalize().map_err(|e| format!("{path}: {e}"));
    }
    let mut existing = joined.clone();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let name = existing
            .file_name()
            .ok_or_else(|| format!("{path}: invalid path"))?
            .to_os_string();
        missing.push(name);
        existing = existing
            .parent()
            .ok_or_else(|| format!("{path}: invalid path"))?
            .to_path_buf();
    }
    let mut abs = existing
        .canonicalize()
        .map_err(|e| format!("{path}: {e}"))?;
    for name in missing.iter().rev() {
        abs.push(name);
    }
    Ok(abs)
}

/// Which side of a file tool is being authorized. Only the app-owned read
/// exemption (global skill dirs) is kind-sensitive; path rules govern reads
/// and writes alike unless the rule sets `mode="ro"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Read,
    Write,
}

impl PathKind {
    fn action(self) -> &'static str {
        match self {
            Self::Read => "reading",
            Self::Write => "writing",
        }
    }
}

/// What a permission check decided, naming the rule that decided it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask { reason: String },
    Deny { reason: String },
}

/// The user's answer to a permission ask, sent back through
/// [`crate::Command::PermissionDecide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionAnswer {
    /// Allow this one call.
    Allow,
    /// Allow and remember the ask's scope for the rest of the session.
    AllowSession,
    /// Allow and widen the grant to the asked file's directory tree for
    /// the rest of the session (path asks only; on other asks the dialog
    /// never offers it, so a stray answer stays a one-shot allow).
    AllowDirSession,
    /// Deny: cuts the turn like any other denial.
    Deny,
}

/// What an "allow for this session" grant covers. Grants are consulted only
/// when the rules settle on `ask`, so a remembered grant never overrides a
/// `deny` verdict.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AskScope {
    /// The canonicalized file path; covers reads and writes of that exact path.
    Path(PathBuf),
    /// The exact command line, whitespace runs collapsed.
    Shell(String),
    /// The agent-facing tool name (e.g. `fetch-json`, `mcp__server__tool`);
    /// covers every later call of that tool.
    Tool(String),
    /// Everything under this directory — the asked file's folder and its
    /// whole subtree (prefix match, like non-exact path rules); remembered
    /// by an "allow all in the same folder" answer.
    Dir(PathBuf),
}

/// Session-scoped memory behind the "allow for this session" answer: the
/// scopes granted so far, consulted before the next ask with the same scope
/// is surfaced. Lives in the [`PermissionGate`] so the consulting side (the
/// paused tools) and the recording side (the answered requests) share one
/// set for the whole run.
#[derive(Clone, Default)]
pub struct SessionGrants(std::sync::Arc<std::sync::Mutex<HashSet<AskScope>>>);

impl SessionGrants {
    fn remember(&self, scope: AskScope) {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(scope);
    }

    fn contains(&self, scope: &AskScope) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains(scope)
    }

    /// Whether a pending ask for `scope` is already granted: the exact
    /// scope, or a remembered directory grant covering the ask's path (the
    /// path being a directory itself, its folder, and every ancestor). A
    /// directory grant only ever widens an `ask`, never a `deny` verdict.
    fn granted(&self, scope: &AskScope) -> bool {
        if self.contains(scope) {
            return true;
        }
        match scope {
            AskScope::Path(path) => path
                .ancestors()
                .any(|dir| self.contains(&AskScope::Dir(dir.to_path_buf()))),
            _ => false,
        }
    }
}

/// A pending permission ask: what the tool wants to run, the scope a
/// session-wide grant would cover (`None` for one-shot asks like scene
/// confirmations), plus how the core task answers it.
pub struct PermissionRequest {
    pub description: String,
    pub scope: Option<AskScope>,
    /// The `/btw` side-question fork that asked, when one did: the core
    /// forwards the ask as a side-question event for that fork's tab, while
    /// the permissions and grants stay the main session's.
    pub side: Option<u64>,
    pub respond: oneshot::Sender<PermissionAnswer>,
}

/// Signals that a permission denial should cut the agent turn: set by the
/// authorize layer on every rule deny and user rejection, consumed by the
/// stream task right after the denied tool's result is persisted, so the turn
/// ends like a user cancel instead of continuing past the denial.
#[derive(Clone, Default)]
pub struct DenyCut(std::sync::Arc<AtomicBool>);

impl DenyCut {
    pub fn trigger(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Consumes the signal, reporting whether it was set.
    pub fn take(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }

    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The channel the tools pause on for `ask` verdicts; the core task forwards
/// requests to the TUI as [`crate::Event::PermissionRequested`] and resolves
/// them with [`crate::Command::PermissionDecide`]. Also owns the session
/// grants: a request whose scope is already granted resolves immediately,
/// and an "allow for this session" answer records the scope here.
#[derive(Clone)]
pub struct PermissionGate {
    tx: mpsc::Sender<PermissionRequest>,
    grants: SessionGrants,
    /// The side-question fork this gate belongs to (`None` for the main
    /// session's turn): tagged onto every ask it sends.
    side: Option<u64>,
}

impl PermissionGate {
    pub fn new(tx: mpsc::Sender<PermissionRequest>) -> Self {
        Self {
            tx,
            grants: SessionGrants::default(),
            side: None,
        }
    }

    /// A gate for one `/btw` side-question fork: the same ask channel and
    /// session grants (permission settings are shared), with its asks tagged
    /// with the fork's id so the TUI shows them in that fork's tab.
    pub fn tagged(&self, side: u64) -> Self {
        Self {
            tx: self.tx.clone(),
            grants: self.grants.clone(),
            side: Some(side),
        }
    }

    /// Blocks until the user allows or denies. A remembered grant for
    /// `scope` — the exact scope, or a directory grant covering a path
    /// scope — resolves without asking; an "allow for this session" answer
    /// records `scope`, and "allow all in the same folder" records the
    /// path's directory. `Ok(false)` is a user denial; a closed channel or a
    /// dropped responder is an error (the turn is being torn down already).
    pub async fn request(
        &self,
        description: String,
        scope: Option<AskScope>,
    ) -> Result<bool, String> {
        if scope
            .as_ref()
            .is_some_and(|scope| self.grants.granted(scope))
        {
            return Ok(true);
        }
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(PermissionRequest {
                description,
                scope: scope.clone(),
                side: self.side,
                respond,
            })
            .await
            .map_err(|_| "permission channel closed".to_string())?;
        let answer = rx
            .await
            .map_err(|_| "permission responder dropped".to_string())?;
        let remembered = match (answer, scope) {
            (PermissionAnswer::AllowSession, Some(scope)) => Some(scope),
            // Widen a path ask to its folder for the rest of the session;
            // other asks cannot be widened (see [`PermissionAnswer`]).
            (PermissionAnswer::AllowDirSession, Some(AskScope::Path(path))) => {
                path.parent().map(|dir| AskScope::Dir(dir.to_path_buf()))
            }
            _ => None,
        };
        if let Some(scope) = remembered {
            self.grants.remember(scope);
        }
        Ok(!matches!(answer, PermissionAnswer::Deny))
    }
}

/// One compiled `paths` rule.
struct CompiledPathRule {
    verb: Verb,
    raw: String,
    path: PathBuf,
    exact: bool,
    except_hidden: bool,
    mode: Mode,
}

/// One compiled `shell-patterns` rule.
struct CompiledShellRule {
    verb: Verb,
    raw: String,
    matcher: ShellMatcher,
}

/// How a shell pattern matches text: the compiled form shared by the
/// `shell-patterns` rules and the decision checks.
#[derive(Clone)]
pub(crate) enum ShellMatcher {
    /// Literal text with word boundaries, matched against the command line
    /// with whitespace runs collapsed.
    Raw(String),
    /// A regular expression, matched as written against the command line.
    Regex(Regex),
}

impl ShellMatcher {
    /// Compile one pattern into its matcher.
    pub(crate) fn compile(pattern: &str, kind: ShellPatternKind) -> Result<Self, String> {
        match kind {
            ShellPatternKind::Raw => Ok(Self::Raw(collapse_whitespace(pattern))),
            ShellPatternKind::Regex => Regex::new(pattern)
                .map(Self::Regex)
                .map_err(|e| format!("invalid regex in shell-patterns rule \"{pattern}\": {e}")),
        }
    }

    /// Match `command`, with its whitespace-collapsed form passed alongside so
    /// a caller matching several patterns collapses once.
    pub(crate) fn matches(&self, command: &str, collapsed: &str) -> bool {
        match self {
            Self::Raw(needle) => contains_word(collapsed, needle),
            Self::Regex(re) => re.is_match(command),
        }
    }
}

/// Compiled `permissions` rules, built once at startup from config (or the
/// built-in defaults when the section is absent). Rules evaluate in
/// declaration order and the first match decides; unmatched requests fall
/// back to the scope's bare verb, then the top-level verb, then `ask`.
pub struct Permissions {
    default: Verb,
    paths_default: Option<Verb>,
    shell_default: Option<Verb>,
    paths: Vec<CompiledPathRule>,
    shell: Vec<CompiledShellRule>,
    /// The config the rules were compiled from, kept so a worktree-scoped
    /// clone can recompile the same rules against the worktree's root
    /// ([`Self::rebase_to`]).
    config: PermissionsConfig,
    /// App-owned skill directories outside the workspace that stay readable.
    read_exempt: Vec<PathBuf>,
    /// The workspace the rules were compiled against: the base every tool
    /// resolves its relative paths and shell cwd from. Held here rather than
    /// read from the process cwd, so one process can drive several workspaces
    /// (one core task per TUI tab).
    workspace_root: PathBuf,
}

impl std::fmt::Debug for Permissions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permissions")
            .field("default", &self.default)
            .field("paths_default", &self.paths_default)
            .field("shell_default", &self.shell_default)
            .field("path_rules", &self.paths.len())
            .field("shell_rules", &self.shell.len())
            .field("workspace_root", &self.workspace_root)
            .finish()
    }
}

impl Permissions {
    /// Compiles the config's permission rules against `workspace_root`.
    /// Fails on an invalid `regex` pattern.
    pub fn build(config: &PermissionsConfig, workspace_root: &Path) -> Result<Self, String> {
        let paths = config
            .paths
            .rules
            .iter()
            .map(|rule| CompiledPathRule::build(rule, workspace_root))
            .collect::<Result<Vec<_>, String>>()?;
        let shell = config
            .shell
            .rules
            .iter()
            .map(CompiledShellRule::build)
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            default: config.default.unwrap_or(Verb::Ask),
            paths_default: config.paths.default,
            shell_default: config.shell.default,
            paths,
            shell,
            config: config.clone(),
            read_exempt: crate::skills::global_skill_dirs(
                dirs::home_dir().as_deref(),
                shuvarie_config::config_dir().ok().as_deref(),
            ),
            workspace_root: workspace_root.to_path_buf(),
        })
    }

    /// The same permission rules recompiled against another workspace root
    /// (a linked worktree). Relative path rules follow the worktree, and
    /// absolute rules keep pointing where the config says.
    pub fn rebase_to(&self, workspace_root: &Path) -> Result<Self, String> {
        Self::build(&self.config, workspace_root)
    }

    /// The workspace these rules were compiled against: the base for every
    /// relative path a tool resolves and the directory `run_shell` starts in.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Canonicalizes a read path against [`Self::workspace_root`] (see
    /// [`resolve_read_at`]). The rules, not this, decide whether it may be
    /// read.
    pub(crate) fn resolve_read(&self, path: &str) -> Result<PathBuf, String> {
        resolve_read_at(&self.workspace_root, path)
    }

    /// Canonicalizes a write path against [`Self::workspace_root`], allowing
    /// targets that do not exist yet (see [`resolve_write_at`]).
    pub(crate) fn resolve_write(&self, path: &str) -> Result<PathBuf, String> {
        resolve_write_at(&self.workspace_root, path)
    }

    /// The decision for a canonicalized file path. `mode="ro"` rules match
    /// only read requests; writes skip them and fall through to later rules.
    pub fn check_path(&self, kind: PathKind, path: &Path) -> Decision {
        if kind == PathKind::Read && self.read_exempt.iter().any(|root| path.starts_with(root)) {
            return Decision::Allow;
        }
        for rule in &self.paths {
            if rule.mode == Mode::Ro && kind == PathKind::Write {
                continue;
            }
            if let Some(decision) = rule.check(path) {
                return decision;
            }
        }
        let (fallback, reason) = match self.paths_default {
            Some(verb) => (verb, format!("paths fallback: {}-all", verb.as_str())),
            None => (
                self.default,
                format!("permissions default: {}-all", self.default.as_str()),
            ),
        };
        verb_decision(fallback, reason)
    }

    /// The decision for a `run_shell` command line: only `shell-patterns`
    /// rules decide commands — path rules never gate shell text — then the
    /// fallback verbs.
    pub fn check_shell(&self, command: &str) -> Decision {
        let collapsed = collapse_whitespace(command);
        for rule in &self.shell {
            if rule.matches(command, &collapsed) {
                return verb_decision(
                    rule.verb,
                    format!("shell-patterns: {} \"{}\"", rule.verb.as_str(), rule.raw),
                );
            }
        }
        let (fallback, reason) = match self.shell_default {
            Some(verb) => (
                verb,
                format!("shell-patterns fallback: {}-all", verb.as_str()),
            ),
            None => (
                self.default,
                format!("permissions default: {}-all", self.default.as_str()),
            ),
        };
        verb_decision(fallback, reason)
    }

    /// The decision for an agent-facing tool call (`tool`-defined and MCP
    /// tools). No dedicated tool-name rules exist yet — a rule scope for
    /// tools can be added later — so the top-level default verb decides; a
    /// configured `tool-check` can tighten it before
    /// [`Self::settle_tool`] acts on the verdict (see
    /// [`Access::authorize_tool`]).
    pub fn check_tool(&self, _tool: &str) -> Decision {
        verb_decision(
            self.default,
            format!("permissions default: {}-all", self.default.as_str()),
        )
    }

    /// The tool verdict before any decision check: the rules' verdict with the
    /// scene's ask overlay composed in. [`Self::settle_tool`] acts on it.
    pub(crate) fn compose_tool(&self, tool: &str, scene_ask: Option<&str>) -> Decision {
        compose_scene_ask(scene_ask, self.check_tool(tool))
    }

    /// Acts on a settled tool verdict: allows it, or asks through the gate and
    /// denies on rejection. Split from [`Self::compose_tool`] so the tool check
    /// can tighten the verdict in between.
    pub(crate) async fn settle_tool(
        &self,
        gate: &PermissionGate,
        cut: &DenyCut,
        tool: &str,
        detail: &str,
        decision: Decision,
    ) -> Result<(), String> {
        match decision {
            Decision::Allow => Ok(()),
            Decision::Deny { reason } => {
                cut.trigger();
                Err(format!("permission denied: {reason}"))
            }
            Decision::Ask { reason } => {
                let description = format!("Allow tool `{tool}`?\n{detail}\n{reason}");
                match gate
                    .request(description, Some(AskScope::Tool(tool.to_string())))
                    .await
                {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        cut.trigger();
                        Err(format!("permission denied by the user: {reason}"))
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    /// Runs a permission check and, for `ask` decisions, pauses on `gate`
    /// until the user answers. Every denial — a matched `deny` rule or a user
    /// rejection — triggers `cut` (the turn ends like a user cancel) and is
    /// an error naming the matched rule.
    pub async fn authorize_path(
        &self,
        gate: &PermissionGate,
        cut: &DenyCut,
        kind: PathKind,
        path: &Path,
        display: &str,
        scene_ask: Option<&str>,
    ) -> Result<(), String> {
        let decision = compose_scene_ask(scene_ask, self.check_path(kind, path));
        match decision {
            Decision::Allow => Ok(()),
            Decision::Deny { reason } => {
                cut.trigger();
                Err(format!("permission denied: {reason}"))
            }
            Decision::Ask { reason } => {
                let description = format!("Allow {} `{display}`?\n{reason}", kind.action());
                let scope = AskScope::Path(path.to_path_buf());
                match gate.request(description, Some(scope)).await {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        cut.trigger();
                        Err(format!("permission denied by the user: {reason}"))
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    /// Asks once through `gate` (a scene's own confirmation, outside the
    /// permission rules). A rejection cuts the turn and errors like a rule
    /// denial.
    pub async fn confirm_scene(
        &self,
        gate: &PermissionGate,
        cut: &DenyCut,
        reason: &str,
    ) -> Result<(), String> {
        match gate.request(reason.to_string(), None).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                cut.trigger();
                Err(format!("denied by the user: {reason}"))
            }
            Err(err) => Err(err),
        }
    }

    /// The shell verdict before any decision check: the rules' verdict with
    /// the scene's ask overlay composed in. [`Self::settle_shell`] acts on it.
    pub(crate) fn compose_shell(&self, command: &str, scene_ask: Option<&str>) -> Decision {
        compose_scene_ask(scene_ask, self.check_shell(command))
    }

    /// Acts on a settled shell verdict: allows it, or asks through the gate
    /// and denies on rejection. Split from [`Self::compose_shell`] so the
    /// decision checks can tighten the verdict in between.
    pub(crate) async fn settle_shell(
        &self,
        gate: &PermissionGate,
        cut: &DenyCut,
        command: &str,
        decision: Decision,
    ) -> Result<(), String> {
        match decision {
            Decision::Allow => Ok(()),
            Decision::Deny { reason } => {
                cut.trigger();
                Err(format!("permission denied: {reason}"))
            }
            Decision::Ask { reason } => {
                let description = format!("Allow running this command?\n{command}\n{reason}");
                let scope = AskScope::Shell(collapse_whitespace(command));
                match gate.request(description, Some(scope)).await {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        cut.trigger();
                        Err(format!("permission denied by the user: {reason}"))
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    /// The `ask`-aware version of [`Self::check_shell`], with no decision
    /// checks (see [`Access::authorize_shell`] for the checked path).
    pub async fn authorize_shell(
        &self,
        gate: &PermissionGate,
        cut: &DenyCut,
        command: &str,
        scene_ask: Option<&str>,
    ) -> Result<(), String> {
        let decision = self.compose_shell(command, scene_ask);
        self.settle_shell(gate, cut, command, decision).await
    }

    /// The ask-aware authorization of a configured (`tool`) or MCP tool call:
    /// `tool` is the agent-facing name, `detail` the human-facing summary of
    /// this specific call (rendered command line or arguments).
    ///
    /// This is the generic tool seam — the tools that have neither a path nor a
    /// command line of their own: the configured `tool` tools and the MCP
    /// tools. The file tools are covered by their own path rules and
    /// `run_shell` by the shell rules plus the `noul` shell check, so each
    /// class of tool already has its own check and this seam is not meant to
    /// double-ask them. No decision check runs here: [`Access::authorize_tool`]
    /// is the checked path, so a caller reaching a provider can tighten the
    /// verdict before it is acted on.
    pub async fn authorize_tool(
        &self,
        gate: &PermissionGate,
        cut: &DenyCut,
        tool: &str,
        detail: &str,
        scene_ask: Option<&str>,
    ) -> Result<(), String> {
        let decision = self.compose_tool(tool, scene_ask);
        self.settle_tool(gate, cut, tool, detail, decision).await
    }

    /// The output watcher for `deny` shell rules: reports the first rule
    /// whose pattern matches captured command output. Any `deny` rule cuts
    /// the turn when its pattern trips the output, so every deny rule is
    /// watched.
    pub fn output_interrupt(&self) -> Option<OutputInterrupt> {
        let rules = self
            .shell
            .iter()
            .filter(|rule| rule.verb == Verb::Deny)
            .map(|rule| (rule.matcher.clone(), rule.raw.clone()))
            .collect::<Vec<_>>();
        (!rules.is_empty()).then_some(OutputInterrupt { rules })
    }
}

impl CompiledPathRule {
    fn build(rule: &PathRuleConfig, root: &Path) -> Result<Self, String> {
        let expanded = shuvarie_config::expand_tilde(&rule.path);
        let candidate = if expanded.is_absolute() {
            expanded
        } else {
            root.join(&expanded)
        };
        let normalized = normalize(&candidate);
        let path = std::fs::canonicalize(&normalized).unwrap_or(normalized);
        Ok(Self {
            verb: rule.verb,
            raw: rule.path.clone(),
            path,
            exact: rule.exact,
            except_hidden: rule.except_hidden,
            mode: rule.mode,
        })
    }

    fn check(&self, path: &Path) -> Option<Decision> {
        if !self.matches(path) {
            return None;
        }
        Some(verb_decision(
            self.verb,
            format!("paths: {} \"{}\"", self.verb.as_str(), self.raw),
        ))
    }

    fn matches(&self, path: &Path) -> bool {
        let matched = if self.exact {
            path == self.path
        } else {
            path.starts_with(&self.path)
        };
        if !matched {
            return false;
        }
        if !self.except_hidden {
            return true;
        }
        let rel = path.strip_prefix(&self.path).unwrap_or(path);
        rel.components().enumerate().all(|(i, comp)| {
            let s = comp.as_os_str().to_string_lossy();
            !(s.starts_with('.') && s != "." && s != "..")
                || (i == 0 && HIDDEN_ROOT_EXEMPT.contains(&&*s))
        })
    }
}

impl CompiledShellRule {
    fn build(rule: &ShellRuleConfig) -> Result<Self, String> {
        Ok(Self {
            verb: rule.verb,
            raw: rule.pattern.clone(),
            matcher: ShellMatcher::compile(&rule.pattern, rule.kind)?,
        })
    }

    fn matches(&self, command: &str, collapsed: &str) -> bool {
        match &self.matcher {
            ShellMatcher::Raw(needle) => contains_word(collapsed, needle),
            ShellMatcher::Regex(re) => re.is_match(command),
        }
    }
}

impl ShellMatcher {
    fn matches_text(&self, text: &str) -> bool {
        match self {
            Self::Raw(needle) => text.contains(needle),
            Self::Regex(re) => re.is_match(text),
        }
    }
}

/// The `deny` output watcher: reports the first rule whose pattern matches
/// captured command output.
pub struct OutputInterrupt {
    rules: Vec<(ShellMatcher, String)>,
}

impl OutputInterrupt {
    /// The matched rule's description, when the captured output trips one.
    pub fn check(&self, text: &str) -> Option<String> {
        self.rules.iter().find_map(|(matcher, raw)| {
            matcher
                .matches_text(text)
                .then(|| format!("shell-patterns: deny \"{raw}\" (matched command output)"))
        })
    }
}

fn verb_decision(verb: Verb, reason: String) -> Decision {
    match verb {
        Verb::Allow => Decision::Allow,
        Verb::Ask => Decision::Ask { reason },
        Verb::Deny => Decision::Deny { reason },
    }
}

/// The scene overlay composed with a permission verdict: an `allow` becomes
/// an ask when the scene demands one; `ask` and `deny` stay (the scene
/// restricts but never loosens the permission engine).
fn compose_scene_ask(scene_ask: Option<&str>, decision: Decision) -> Decision {
    match (scene_ask, decision) {
        (Some(reason), Decision::Allow) => Decision::Ask {
            reason: reason.to_string(),
        },
        (_, decision) => decision,
    }
}

/// The permission engine plus its ask gate and deny-cut signal, cloned into
/// every gated tool as one handle.
#[derive(Clone)]
pub struct Access {
    permissions: std::sync::Arc<Permissions>,
    gate: PermissionGate,
    deny_cut: DenyCut,
    /// The decision checks that tighten verdicts: the shell checks for
    /// `run_shell` and the tool check for the generic tool seam. `None` = the
    /// rules alone decide; set once at startup ([`Access::with_decisions`]).
    decisions: Option<crate::decisions::SharedDecisions>,
    /// The scene's force-ask overlay for one tool: `Some(reason)` turns an
    /// `allow` verdict into an ask before it is granted. Set per tool at
    /// roster-build time (`Access::for_tool`); `None` = no scene overlay.
    scene_ask: Option<String>,
}

impl Access {
    pub fn new(
        permissions: std::sync::Arc<Permissions>,
        gate: PermissionGate,
        deny_cut: DenyCut,
    ) -> Self {
        Self {
            permissions,
            gate,
            deny_cut,
            decisions: None,
            scene_ask: None,
        }
    }

    /// Attach the decision service, whose configured shell checks tighten
    /// `run_shell` verdicts and whose tool check tightens the generic tool
    /// seam. Without it the rules alone decide.
    pub fn with_decisions(mut self, decisions: crate::decisions::SharedDecisions) -> Self {
        self.decisions = Some(decisions);
        self
    }

    /// A clone for one `/btw` side-question fork: the same permission rules,
    /// ask channel, and session grants, but its own deny-cut signal and asks
    /// tagged with `id`. A denial in the side run then cuts only that run,
    /// never the main turn, and its prompts land in the fork's own tab.
    pub fn for_side_question(&self, id: u64) -> Self {
        Self {
            deny_cut: DenyCut::default(),
            gate: self.gate.tagged(id),
            ..self.clone()
        }
    }

    /// Clones the access for one tool, applying the scene's ask overlay: a
    /// scene `ask` turns an `allow` into an ask. Denials stay denials — the
    /// scene restricts but never loosens the permission engine.
    pub fn for_tool(&self, tool: &str, scene: &crate::scenes::ToolScene) -> Self {
        Self {
            scene_ask: scene
                .forces_ask(tool)
                .then(|| format!("scene requires confirmation for `{tool}`")),
            ..self.clone()
        }
    }

    /// The scene's ask overlay for this tool, if any (drives the `ask-first`
    /// wrappers for tools that do not authorize through the permission
    /// engine).
    pub fn scene_ask_reason(&self) -> Option<&str> {
        self.scene_ask.as_deref()
    }

    /// The decision service attached to this access, when one is configured:
    /// the `decide` tool reaches the definitions and connection through it.
    /// `None` = decision models are not wired into this access at all.
    pub fn decisions(&self) -> Option<&std::sync::Arc<crate::decisions::Decisions>> {
        self.decisions.as_ref()
    }

    /// The workspace this access resolves paths against: the tab's (or the
    /// single run's) working directory, captured when the rules were compiled.
    pub fn workspace_root(&self) -> &Path {
        self.permissions.workspace_root()
    }

    /// Canonicalizes a read path against [`Self::workspace_root`].
    pub fn resolve_read(&self, path: &str) -> Result<PathBuf, String> {
        self.permissions.resolve_read(path)
    }

    /// Canonicalizes a write path against [`Self::workspace_root`], allowing
    /// targets that do not exist yet.
    pub fn resolve_write(&self, path: &str) -> Result<PathBuf, String> {
        self.permissions.resolve_write(path)
    }

    /// A clone of this access whose workspace root is `root`: the same
    /// permission rules (recompiled against `root`), ask gate, session
    /// grants, deny-cut signal, decision service, and scene overlay, but
    /// resolving every tool path and `run_shell` cwd inside `root`. Used to
    /// scope a forked subagent to its own worktree.
    pub fn with_workspace_root(&self, root: &Path) -> Result<Self, String> {
        let permissions = std::sync::Arc::new(self.permissions.rebase_to(root)?);
        Ok(Self {
            permissions,
            ..self.clone()
        })
    }

    /// Authorizes a canonicalized file path (see
    /// [`Permissions::authorize_path`]).
    pub async fn authorize_path(
        &self,
        kind: PathKind,
        path: &Path,
        display: &str,
    ) -> Result<(), String> {
        self.permissions
            .authorize_path(
                &self.gate,
                &self.deny_cut,
                kind,
                path,
                display,
                self.scene_ask.as_deref(),
            )
            .await
    }

    /// Authorizes a `run_shell` command line (see
    /// [`Permissions::authorize_shell`]).
    pub async fn authorize_shell(&self, command: &str) -> Result<(), String> {
        let verdict = self
            .permissions
            .compose_shell(command, self.scene_ask.as_deref());
        // The decision checks run last and can only tighten: an `allow` the
        // rules granted becomes an `ask` when a decision reads the command as
        // suspicious. A command already denied never reaches a provider.
        let verdict = match &self.decisions {
            Some(decisions) => decisions.check_shell(command, verdict).await,
            None => verdict,
        };
        self.permissions
            .settle_shell(&self.gate, &self.deny_cut, command, verdict)
            .await
    }

    /// Authorizes a configured (`tool`) or MCP tool call by its agent-facing
    /// name, with a human-readable summary of this call (see
    /// [`Permissions::authorize_tool`]).
    ///
    /// The configured `tool-check` is consulted here, between the rules'
    /// verdict (with the scene's ask overlay) and acting on it, so a call the
    /// rules already deny is never spent on a provider. This is the seam the
    /// MCP tools and the configured `tool` tools authorize through; the file
    /// tools are covered by their path rules and `run_shell` by the shell rules
    /// plus the `noul` shell check, so no class of tool is asked twice.
    pub async fn authorize_tool(&self, tool: &str, detail: &str) -> Result<(), String> {
        let verdict = self
            .permissions
            .compose_tool(tool, self.scene_ask.as_deref());
        let verdict = match &self.decisions {
            Some(decisions) => decisions.check_tool(tool, detail, verdict).await,
            None => verdict,
        };
        self.permissions
            .settle_tool(&self.gate, &self.deny_cut, tool, detail, verdict)
            .await
    }

    /// Asks once (a scene's own confirmation, outside the permission rules).
    /// A rejection cuts the turn and errors like a rule denial.
    pub async fn confirm_scene(&self, reason: &str) -> Result<(), String> {
        self.permissions
            .confirm_scene(&self.gate, &self.deny_cut, reason)
            .await
    }

    /// The `deny` output watcher, if any deny rules are configured.
    pub fn output_interrupt(&self) -> Option<OutputInterrupt> {
        self.permissions.output_interrupt()
    }

    /// Flags the turn for cutting; `run_shell` calls this when a deny rule
    /// trips the captured output of a running command.
    pub fn trigger_cut(&self) {
        self.deny_cut.trigger();
    }

    /// The turn-cut signal, shared with the stream task that consumes it.
    pub fn turn_cut(&self) -> &DenyCut {
        &self.deny_cut
    }
}

/// Collapses every whitespace run to a single space, so a multi-word pattern
/// matches however the command happened to be spaced.
pub(crate) fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        }
    }
    out
}

/// Substring match flanked by non-alphanumeric ASCII (or the string edges),
/// so `rm` matches `rm -rf` and `x;rm` but not `firm` or `rmrf`.
fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let at = start + pos;
        let end = at + needle.len();
        let left_ok = at == 0 || !haystack[..at].ends_with(|c: char| c.is_ascii_alphanumeric());
        let right_ok = end == haystack.len()
            || !haystack[end..].starts_with(|c: char| c.is_ascii_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        start = end;
    }
    false
}

/// Lexically resolves `.` and `..` (keeping `..` chains that climb past a
/// relative path's start, and clamping at a filesystem root).
fn normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    let mut absolute = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => parts.push(prefix.as_os_str().to_os_string()),
            Component::RootDir => {
                absolute = true;
                parts.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let popped = !parts.is_empty()
                    && parts.last().is_some_and(|p| p != "..")
                    && parts.pop().is_some();
                if !popped && !absolute {
                    parts.push("..".into());
                }
            }
            Component::Normal(name) => parts.push(name.to_os_string()),
        }
    }
    let mut out = PathBuf::new();
    if absolute {
        out.push("/");
    }
    for part in parts {
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuvarie_config::{
        Mode, PathRule, PermissionsConfig, RuleSet, ShellPatternKind, ShellRule, Verb,
    };

    fn builtin() -> Permissions {
        Permissions::build(&PermissionsConfig::builtin(), Path::new("/ws")).unwrap()
    }

    fn config(default: Option<Verb>, paths: Vec<PathRule>, shell: Vec<ShellRule>) -> Permissions {
        config_scoped(default, None, paths, None, shell)
    }

    fn config_scoped(
        default: Option<Verb>,
        paths_default: Option<Verb>,
        paths: Vec<PathRule>,
        shell_default: Option<Verb>,
        shell: Vec<ShellRule>,
    ) -> Permissions {
        Permissions::build(
            &PermissionsConfig {
                default,
                paths: RuleSet {
                    default: paths_default,
                    rules: paths,
                },
                checks: Vec::new(),
                tool_check: None,
                shell: RuleSet {
                    default: shell_default,
                    rules: shell,
                },
            },
            Path::new("/ws"),
        )
        .unwrap()
    }

    fn path_rule(verb: Verb, path: &str) -> PathRule {
        PathRule {
            verb,
            path: path.to_string(),
            except_hidden: false,
            exact: false,
            mode: Mode::Rw,
        }
    }

    fn shell_rule(verb: Verb, pattern: &str) -> ShellRule {
        ShellRule {
            verb,
            pattern: pattern.to_string(),
            kind: ShellPatternKind::Raw,
        }
    }

    #[test]
    fn builtin_paths_allow_workspace_but_ask_hidden_and_outside() {
        let perms = builtin();
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/src/main.rs")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Write, Path::new("/ws/src/main.rs")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/.env")),
            Decision::Ask {
                reason: "permissions default: ask-all".into()
            }
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/etc/hosts")),
            Decision::Ask {
                reason: "permissions default: ask-all".into()
            }
        );
    }

    #[test]
    fn builtin_keeps_root_exemptions_and_global_skill_reads() {
        let perms = builtin();
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/.agents/skills/x")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(
                PathKind::Write,
                Path::new(&format!(
                    "/ws/{}/data.db",
                    shuvarie_config::WORKSPACE_DIR_NAME
                ))
            ),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/.agents/.secrets/key")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/sub/.agents/x")),
            Decision::Ask {
                reason: "permissions default: ask-all".into()
            }
        );
        let Some(home) = dirs::home_dir() else {
            return;
        };
        assert_eq!(
            perms.check_path(PathKind::Read, &home.join(".agents/skills/tokio/SKILL.md")),
            Decision::Allow
        );
    }

    /// The builtin allows the git, forge, and agent-owned dot paths — the
    /// hidden entries inside them included — without asking; other root
    /// dot files and git-prefixed names beyond the enumerated metadata
    /// (`.gitignore` and friends) still ask.
    #[test]
    fn builtin_allows_agent_and_git_dot_paths_without_asking() {
        let perms = builtin();
        for dir in [".github", ".gitlab", ".gitea", ".forgejo"] {
            let visible = format!("/ws/{dir}/workflows/ci.yml");
            assert_eq!(
                perms.check_path(PathKind::Read, Path::new(&visible)),
                Decision::Allow,
                "{dir}"
            );
            let hidden = format!("/ws/{dir}/.hidden");
            assert_eq!(
                perms.check_path(PathKind::Read, Path::new(&hidden)),
                Decision::Allow,
                "{dir}"
            );
        }
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/.gitignore")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Write, Path::new("/ws/.git/config")),
            Decision::Allow
        );
        // Unlisted git-prefixed names beyond the enumerated metadata ask.
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/.gitlab-ci.yml")),
            Decision::Ask {
                reason: "permissions default: ask-all".into()
            }
        );
    }

    #[test]
    fn first_match_wins_with_scope_fallback() {
        let perms = config(
            Some(Verb::Allow),
            vec![
                path_rule(Verb::Ask, "/ws/secrets/public"),
                path_rule(Verb::Deny, "/ws/secrets"),
            ],
            vec![shell_rule(Verb::Ask, "make")],
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/secrets/key")),
            Decision::Deny {
                reason: "paths: deny \"/ws/secrets\"".into()
            }
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/secrets/public/x")),
            Decision::Ask {
                reason: "paths: ask \"/ws/secrets/public\"".into()
            }
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/other")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_shell("make build"),
            Decision::Ask {
                reason: "shell-patterns: ask \"make\"".into()
            }
        );
        assert_eq!(perms.check_shell("cargo test"), Decision::Allow);
    }

    #[test]
    fn exact_rules_match_only_the_path_itself() {
        let perms = config_scoped(
            Some(Verb::Deny),
            Some(Verb::Deny),
            vec![PathRule {
                verb: Verb::Allow,
                path: "/ws/file".into(),
                except_hidden: false,
                exact: true,
                mode: Mode::Rw,
            }],
            None,
            Vec::new(),
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/file")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/file/sub")),
            Decision::Deny {
                reason: "paths fallback: deny-all".into()
            }
        );
    }

    #[test]
    fn except_hidden_skips_rules_for_hidden_targets() {
        let perms = config_scoped(
            Some(Verb::Deny),
            Some(Verb::Deny),
            vec![PathRule {
                verb: Verb::Allow,
                path: "/ws".into(),
                except_hidden: true,
                exact: false,
                mode: Mode::Rw,
            }],
            None,
            Vec::new(),
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/x")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/.env")),
            Decision::Deny {
                reason: "paths fallback: deny-all".into()
            }
        );
    }

    #[test]
    fn tilde_expands_at_build_time() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let perms = config_scoped(
            Some(Verb::Deny),
            Some(Verb::Deny),
            vec![path_rule(Verb::Allow, "~/.ssh")],
            None,
            Vec::new(),
        );
        assert_eq!(
            perms.check_path(PathKind::Read, &home.join(".ssh/id_rsa")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Read, &home.join(".ssh/hosts/d")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Read, &home.join(".sshrc")),
            Decision::Deny {
                reason: "paths fallback: deny-all".into()
            }
        );
    }

    #[test]
    fn raw_shell_patterns_match_with_word_boundaries() {
        let perms = config(
            Some(Verb::Allow),
            Vec::new(),
            vec![
                shell_rule(Verb::Ask, "rm"),
                shell_rule(Verb::Deny, "git push --force"),
            ],
        );
        for command in ["rm -rf /", "echo x;rm y", "sudo rm x"] {
            assert_eq!(
                perms.check_shell(command),
                Decision::Ask {
                    reason: "shell-patterns: ask \"rm\"".into()
                },
                "{command}"
            );
        }
        assert_eq!(perms.check_shell("firm -rf /"), Decision::Allow);
        assert_eq!(perms.check_shell("echo rmrf"), Decision::Allow);
        assert_eq!(
            perms.check_shell("git push --force origin main"),
            Decision::Deny {
                reason: "shell-patterns: deny \"git push --force\"".into()
            }
        );
        assert_eq!(
            perms.check_shell("git\tpush\n--force"),
            Decision::Deny {
                reason: "shell-patterns: deny \"git push --force\"".into()
            }
        );
        assert_eq!(perms.check_shell("git push"), Decision::Allow);
    }

    #[test]
    fn regex_rules_match_as_written() {
        let perms = Permissions::build(
            &PermissionsConfig {
                default: Some(Verb::Allow),
                paths: RuleSet::default(),
                checks: Vec::new(),
                tool_check: None,
                shell: RuleSet {
                    default: None,
                    rules: vec![ShellRule {
                        verb: Verb::Deny,
                        pattern: "rm (-rf|-fr|--force --recursive)".to_string(),
                        kind: ShellPatternKind::Regex,
                    }],
                },
            },
            Path::new("/ws"),
        )
        .unwrap();
        for command in ["rm -rf /tmp", "rm --force --recursive /tmp"] {
            assert_eq!(
                perms.check_shell(command),
                Decision::Deny {
                    reason: "shell-patterns: deny \"rm (-rf|-fr|--force --recursive)\"".into()
                },
                "{command}"
            );
        }
        assert_eq!(perms.check_shell("rm /tmp"), Decision::Allow);
    }

    #[test]
    fn invalid_regex_fails_build() {
        let err = Permissions::build(
            &PermissionsConfig {
                default: None,
                paths: RuleSet::default(),
                checks: Vec::new(),
                tool_check: None,
                shell: RuleSet {
                    default: None,
                    rules: vec![ShellRule {
                        verb: Verb::Deny,
                        pattern: "rm (".to_string(),
                        kind: ShellPatternKind::Regex,
                    }],
                },
            },
            Path::new("/ws"),
        )
        .unwrap_err();
        assert!(err.contains("invalid regex"), "{err}");
    }

    #[test]
    fn path_rules_never_gate_shell_commands() {
        let perms = config_scoped(
            Some(Verb::Ask),
            None,
            vec![
                PathRule {
                    verb: Verb::Deny,
                    path: "~/.ssh".into(),
                    except_hidden: false,
                    exact: false,
                    mode: Mode::Rw,
                },
                PathRule {
                    verb: Verb::Allow,
                    path: "/ws".into(),
                    except_hidden: false,
                    exact: false,
                    mode: Mode::Ro,
                },
            ],
            Some(Verb::Deny),
            Vec::new(),
        );
        assert_eq!(
            perms.check_shell("cat ~/.ssh/id_rsa"),
            Decision::Deny {
                reason: "shell-patterns fallback: deny-all".into()
            },
            "a path deny never bridges into shell text"
        );
        assert_eq!(
            perms.check_shell("cat /ws/file"),
            Decision::Deny {
                reason: "shell-patterns fallback: deny-all".into()
            },
            "a ro file allowance never grants a command"
        );
    }

    #[test]
    fn mode_ro_rules_match_reads_but_skip_writes() {
        let perms = config_scoped(
            Some(Verb::Deny),
            Some(Verb::Deny),
            vec![PathRule {
                verb: Verb::Allow,
                path: "/ws".into(),
                except_hidden: false,
                exact: false,
                mode: Mode::Ro,
            }],
            None,
            Vec::new(),
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/file")),
            Decision::Allow
        );
        assert_eq!(
            perms.check_path(PathKind::Write, Path::new("/ws/file")),
            Decision::Deny {
                reason: "paths fallback: deny-all".into()
            },
            "ro rules never decide writes"
        );
    }

    #[test]
    fn mode_ro_rules_fall_through_to_later_rules() {
        let perms = config_scoped(
            Some(Verb::Deny),
            None,
            vec![
                PathRule {
                    verb: Verb::Allow,
                    path: "/ws".into(),
                    except_hidden: false,
                    exact: false,
                    mode: Mode::Ro,
                },
                path_rule(Verb::Ask, "/ws"),
            ],
            None,
            Vec::new(),
        );
        assert_eq!(
            perms.check_path(PathKind::Read, Path::new("/ws/file")),
            Decision::Allow,
            "first matching ro rule wins for reads"
        );
        assert_eq!(
            perms.check_path(PathKind::Write, Path::new("/ws/file")),
            Decision::Ask {
                reason: "paths: ask \"/ws\"".into()
            },
            "writes reach the next rule"
        );
    }

    #[test]
    fn builtin_shell_allows_all_commands() {
        let perms = builtin();
        assert_eq!(perms.check_shell("rm -rf target"), Decision::Allow);
        assert_eq!(perms.check_shell("sudo apt install"), Decision::Allow);
        assert_eq!(perms.check_shell("cargo build"), Decision::Allow);
    }

    #[tokio::test]
    async fn authorize_triggers_the_cut_on_every_denial() {
        let (tx, rx) = mpsc::channel::<PermissionRequest>(8);
        let gate = PermissionGate::new(tx);
        let cut = DenyCut::default();
        let perms = std::sync::Arc::new(config_scoped(
            Some(Verb::Allow),
            Some(Verb::Ask),
            vec![],
            None,
            vec![shell_rule(Verb::Deny, "sudo")],
        ));
        let rx = std::sync::Arc::new(tokio::sync::Mutex::new(rx));
        let answer = |allow: PermissionAnswer| {
            let rx = rx.clone();
            async move {
                rx.lock()
                    .await
                    .recv()
                    .await
                    .unwrap()
                    .respond
                    .send(allow)
                    .ok()
            }
        };

        let cut1 = cut.clone();
        let err = perms
            .authorize_shell(&gate, &cut1, "sudo apt install", None)
            .await
            .unwrap_err();
        assert!(err.contains("shell-patterns: deny"), "{err}");
        assert!(cut1.is_set(), "rule deny triggers the cut");
        assert!(cut.take());

        let cut2 = cut.clone();
        let perms2 = perms.clone();
        let gate2 = gate.clone();
        let allow = answer(PermissionAnswer::Deny);
        let denied = tokio::spawn(async move {
            perms2
                .authorize_path(
                    &gate2,
                    &cut2,
                    PathKind::Read,
                    Path::new("/etc/hosts"),
                    "/etc/hosts",
                    None,
                )
                .await
        });
        allow.await.unwrap();
        let err = denied.await.unwrap().unwrap_err();
        assert!(err.contains("denied by the user"), "{err}");
        assert!(cut.is_set(), "user denial triggers the cut");
        assert!(cut.take());

        let cut3 = cut.clone();
        let perms3 = perms.clone();
        let gate3 = gate.clone();
        let allow = answer(PermissionAnswer::Allow);
        let granted = tokio::spawn(async move {
            perms3
                .authorize_path(
                    &gate3,
                    &cut3,
                    PathKind::Read,
                    Path::new("/etc/hosts"),
                    "/etc/hosts",
                    None,
                )
                .await
        });
        allow.await.unwrap();
        assert!(granted.await.unwrap().is_ok());
        assert!(!cut.is_set(), "allowing never triggers the cut");
    }

    #[tokio::test]
    async fn session_grant_skips_repeated_path_asks() {
        let (tx, mut rx) = mpsc::channel::<PermissionRequest>(8);
        let gate = PermissionGate::new(tx);
        let cut = DenyCut::default();
        let perms = std::sync::Arc::new(config_scoped(
            Some(Verb::Allow),
            Some(Verb::Ask),
            vec![],
            None,
            vec![],
        ));

        let first = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                perms
                    .authorize_path(
                        &gate,
                        &cut,
                        PathKind::Read,
                        Path::new("/etc/hosts"),
                        "/etc/hosts",
                        None,
                    )
                    .await
            })
        };
        let request = rx.recv().await.unwrap();
        assert!(matches!(
            request.scope,
            Some(AskScope::Path(ref path)) if path == Path::new("/etc/hosts")
        ));
        request.respond.send(PermissionAnswer::AllowSession).ok();
        assert!(first.await.unwrap().is_ok());

        // The granted path stops pausing, reads and writes alike.
        perms
            .authorize_path(
                &gate,
                &cut,
                PathKind::Read,
                Path::new("/etc/hosts"),
                "/etc/hosts",
                None,
            )
            .await
            .unwrap();
        perms
            .authorize_path(
                &gate,
                &cut,
                PathKind::Write,
                Path::new("/etc/hosts"),
                "/etc/hosts",
                None,
            )
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "granted asks must not surface again"
        );

        // A different path still asks.
        let other = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                perms
                    .authorize_path(
                        &gate,
                        &cut,
                        PathKind::Read,
                        Path::new("/etc/passwd"),
                        "/etc/passwd",
                        None,
                    )
                    .await
            })
        };
        let request = rx.recv().await.unwrap();
        assert!(matches!(
            request.scope,
            Some(AskScope::Path(ref path)) if path == Path::new("/etc/passwd")
        ));
        request.respond.send(PermissionAnswer::Allow).ok();
        assert!(other.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn dir_session_grant_covers_the_folder_tree() {
        let (tx, mut rx) = mpsc::channel::<PermissionRequest>(8);
        let gate = PermissionGate::new(tx);
        let cut = DenyCut::default();
        // A deny rule inside the requested folder stays binding: grants only
        // widen `ask` verdicts.
        let perms = std::sync::Arc::new(config_scoped(
            Some(Verb::Allow),
            Some(Verb::Ask),
            vec![path_rule(Verb::Deny, "/etc/net/hosts.deny")],
            None,
            vec![],
        ));

        let first = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                perms
                    .authorize_path(
                        &gate,
                        &cut,
                        PathKind::Read,
                        Path::new("/etc/net/hosts"),
                        "/etc/net/hosts",
                        None,
                    )
                    .await
            })
        };
        let request = rx.recv().await.unwrap();
        assert!(matches!(
            request.scope,
            Some(AskScope::Path(ref path)) if path == Path::new("/etc/net/hosts")
        ));
        request.respond.send(PermissionAnswer::AllowDirSession).ok();
        assert!(first.await.unwrap().is_ok());

        // Siblings, deeper descendants, and the asked folder itself stop
        // pausing, reads and writes alike.
        perms
            .authorize_path(
                &gate,
                &cut,
                PathKind::Read,
                Path::new("/etc/net/hosts.allow"),
                "/etc/net/hosts.allow",
                None,
            )
            .await
            .unwrap();
        perms
            .authorize_path(
                &gate,
                &cut,
                PathKind::Write,
                Path::new("/etc/net/conf.d/base"),
                "/etc/net/conf.d/base",
                None,
            )
            .await
            .unwrap();
        perms
            .authorize_path(
                &gate,
                &cut,
                PathKind::Read,
                Path::new("/etc/net"),
                "/etc/net",
                None,
            )
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "a folder grant must keep covering the folder"
        );

        // A deny rule inside the granted folder still denies.
        let deny = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                perms
                    .authorize_path(
                        &gate,
                        &cut,
                        PathKind::Read,
                        Path::new("/etc/net/hosts.deny"),
                        "/etc/net/hosts.deny",
                        None,
                    )
                    .await
            })
        };
        let err = deny.await.unwrap().unwrap_err();
        assert!(err.contains("paths: deny"), "{err}");
        assert!(cut.is_set(), "the denied call still cuts the turn");
        assert!(cut.take());

        // Another folder still asks.
        let other = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                perms
                    .authorize_path(
                        &gate,
                        &cut,
                        PathKind::Read,
                        Path::new("/etc/passwd"),
                        "/etc/passwd",
                        None,
                    )
                    .await
            })
        };
        let request = rx.recv().await.unwrap();
        assert!(matches!(
            request.scope,
            Some(AskScope::Path(ref path)) if path == Path::new("/etc/passwd")
        ));
        request.respond.send(PermissionAnswer::Allow).ok();
        assert!(other.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn dir_answer_on_non_path_asks_stays_one_shot() {
        let (tx, mut rx) = mpsc::channel::<PermissionRequest>(8);
        let gate = PermissionGate::new(tx);
        let cut = DenyCut::default();
        let perms = std::sync::Arc::new(config_scoped(
            Some(Verb::Allow),
            None,
            vec![],
            Some(Verb::Ask),
            vec![],
        ));

        let first = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(
                async move { perms.authorize_shell(&gate, &cut, "cargo test", None).await },
            )
        };
        let request = rx.recv().await.unwrap();
        request.respond.send(PermissionAnswer::AllowDirSession).ok();
        assert!(first.await.unwrap().is_ok());

        // Without a path scope there is nothing to widen: the same command
        // asks again.
        let second = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(
                async move { perms.authorize_shell(&gate, &cut, "cargo test", None).await },
            )
        };
        let request = rx.recv().await.unwrap();
        request.respond.send(PermissionAnswer::Allow).ok();
        assert!(second.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn tool_ask_denies_and_session_grants_by_name() {
        let (tx, mut rx) = mpsc::channel::<PermissionRequest>(8);
        let gate = PermissionGate::new(tx);
        let cut = DenyCut::default();
        // The default verb drives tool authorization (there are no
        // tool-specific rule sets yet).
        let perms = std::sync::Arc::new(config_scoped(Some(Verb::Ask), None, vec![], None, vec![]));

        // A user rejection denies the call and cuts the turn.
        let denied = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                perms
                    .authorize_tool(&gate, &cut, "fetch-json", "Command: `curl …`", None)
                    .await
            })
        };
        let request = rx.recv().await.unwrap();
        assert!(request.description.contains("Allow tool `fetch-json`?"));
        assert!(request.description.contains("Command: `curl …`"));
        assert!(matches!(
            request.scope,
            Some(AskScope::Tool(ref name)) if name == "fetch-json"
        ));
        request.respond.send(PermissionAnswer::Deny).ok();
        let err = denied.await.unwrap().unwrap_err();
        assert!(err.contains("permission denied by the user"), "{err}");
        assert!(cut.is_set(), "a user rejection must flag the turn cut");

        // An "allow for this session" answer grants the tool for the session.
        let granted = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                perms
                    .authorize_tool(&gate, &cut, "fetch-json", "second call", None)
                    .await
            })
        };
        let request = rx.recv().await.unwrap();
        request.respond.send(PermissionAnswer::AllowSession).ok();
        granted.await.unwrap().unwrap();
        perms
            .authorize_tool(&gate, &cut, "fetch-json", "third call", None)
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "a session grant must cover the tool name"
        );
    }

    #[tokio::test]
    async fn shell_session_grant_matches_the_collapsed_command() {
        let (tx, mut rx) = mpsc::channel::<PermissionRequest>(8);
        let gate = PermissionGate::new(tx);
        let cut = DenyCut::default();
        let perms = std::sync::Arc::new(config_scoped(
            Some(Verb::Allow),
            None,
            vec![],
            Some(Verb::Ask),
            vec![],
        ));

        let first = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            tokio::spawn(async move {
                perms
                    .authorize_shell(&gate, &cut, "cargo  test", None)
                    .await
            })
        };
        let request = rx.recv().await.unwrap();
        assert_eq!(
            request.scope,
            Some(AskScope::Shell("cargo test".to_string()))
        );
        request.respond.send(PermissionAnswer::AllowSession).ok();
        assert!(first.await.unwrap().is_ok());

        // The same command under different spacing is remembered too.
        perms
            .authorize_shell(&gate, &cut, "cargo  test", None)
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "granted commands must not surface again"
        );
    }

    #[test]
    fn output_interrupt_watches_every_deny_rule() {
        let perms = Permissions::build(
            &PermissionsConfig {
                default: Some(Verb::Allow),
                paths: RuleSet::default(),
                checks: Vec::new(),
                tool_check: None,
                shell: RuleSet {
                    default: None,
                    rules: vec![
                        ShellRule {
                            verb: Verb::Deny,
                            pattern: "sudo".to_string(),
                            kind: ShellPatternKind::Raw,
                        },
                        ShellRule {
                            verb: Verb::Ask,
                            pattern: "secret".to_string(),
                            kind: ShellPatternKind::Raw,
                        },
                        ShellRule {
                            verb: Verb::Deny,
                            pattern: "rm (-rf|-fr)".to_string(),
                            kind: ShellPatternKind::Regex,
                        },
                    ],
                },
            },
            Path::new("/ws"),
        )
        .unwrap();
        let interrupt = perms.output_interrupt().expect("watcher built");
        assert_eq!(
            interrupt.check("Password: \nsudo: permission denied"),
            Some("shell-patterns: deny \"sudo\" (matched command output)".into())
        );
        assert_eq!(
            interrupt.check("error: rm -rf refused"),
            Some("shell-patterns: deny \"rm (-rf|-fr)\" (matched command output)".into())
        );
        assert_eq!(interrupt.check("plain output"), None);
        assert!(builtin().output_interrupt().is_none());
    }

    #[test]
    fn normalize_resolves_dot_components() {
        assert_eq!(normalize(Path::new("/ws/./a/../b")), PathBuf::from("/ws/b"));
        assert_eq!(normalize(Path::new("a/../b")), PathBuf::from("b"));
        assert_eq!(normalize(Path::new("a/../../b")), PathBuf::from("../b"));
        assert_eq!(normalize(Path::new("../a")), PathBuf::from("../a"));
        assert_eq!(normalize(Path::new("/..")), PathBuf::from("/"));
    }

    /// Rebasing a permission set onto a worktree recompiles the same relative
    /// rules against the worktree root: a rule that allowed the workspace
    /// subtree now covers the worktree's copy of it, and the worktree's own
    /// root is what relative tool paths resolve against.
    #[test]
    fn rebasing_moves_relative_rules_to_the_worktree_root() {
        let dir = tempfile::Builder::new()
            .prefix("shuvarie-perms-rebase-")
            .tempdir()
            .unwrap();
        let project = dir.path().join("project");
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(project.join("sub")).unwrap();
        std::fs::create_dir_all(worktree.join("sub")).unwrap();
        let project = project.canonicalize().unwrap();
        let worktree = worktree.canonicalize().unwrap();
        let config = PermissionsConfig {
            default: Some(Verb::Deny),
            paths: RuleSet {
                default: None,
                rules: vec![path_rule(Verb::Allow, "sub")],
            },
            checks: Vec::new(),
            tool_check: None,
            shell: RuleSet::default(),
        };
        let base = Permissions::build(&config, &project).unwrap();
        let rebased = base.rebase_to(&worktree).unwrap();
        assert_eq!(rebased.workspace_root(), worktree);
        assert_eq!(
            base.check_path(PathKind::Read, &project.join("sub/a.txt")),
            Decision::Allow
        );
        assert_eq!(
            rebased.check_path(PathKind::Read, &worktree.join("sub/a.txt")),
            Decision::Allow,
            "the relative allow rule follows the worktree"
        );
        assert!(
            matches!(
                rebased.check_path(PathKind::Read, &project.join("sub/a.txt")),
                Decision::Deny { .. }
            ),
            "the project root is no longer covered by the rebased rule"
        );
        assert_eq!(
            rebased.resolve_write("sub/new.txt").unwrap(),
            worktree.join("sub/new.txt")
        );
    }

    /// A decision check is invisible unless its reason reaches the user: the
    /// verdict only tightens an `allow` into an `ask`, so the prompt is the one
    /// place the decision, the probability it read, and the threshold are
    /// reported. (The check reads a `noul` probability and never the answer's
    /// `confidence`, which measures distribution concentration rather than the
    /// chance the answer is right.)
    #[tokio::test]
    async fn a_decision_reason_is_shown_in_the_permission_prompt() {
        let (tx, mut rx) = mpsc::channel::<PermissionRequest>(8);
        let gate = PermissionGate::new(tx);
        let cut = DenyCut::default();
        // The command the rules alone would have allowed.
        let perms =
            std::sync::Arc::new(config_scoped(Some(Verb::Allow), None, vec![], None, vec![]));
        let reason =
            "decision `safety` reads this command as suspicious (0.97 \u{2265} 0.50)".to_string();

        let asking = {
            let perms = perms.clone();
            let gate = gate.clone();
            let cut = cut.clone();
            let reason = reason.clone();
            tokio::spawn(async move {
                perms
                    .settle_shell(&gate, &cut, "rm -rf /", Decision::Ask { reason })
                    .await
            })
        };
        let request = rx.recv().await.unwrap();
        assert!(
            request.description.contains("Allow running this command?"),
            "{}",
            request.description
        );
        assert!(
            request.description.contains("rm -rf /"),
            "{}",
            request.description
        );
        assert!(
            request.description.contains(&reason),
            "the decision's reason must reach the prompt: {}",
            request.description
        );
        request.respond.send(PermissionAnswer::Allow).ok();
        assert!(asking.await.unwrap().is_ok());
    }
}
