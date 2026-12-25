//! Permission rules: verbs, path and shell rules, checks, and the
//! built-in policy.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Allow,
    Ask,
    Deny,
}

impl Verb {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// A permission rule scope: an optional bare `-all` fallback verb (falling
/// back to the top-level verb when unset) plus the rules in declaration
/// order — the first matching rule decides.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleSet<R> {
    /// The scope's bare verb (`allow-all` / `ask-all` / `deny-all`).
    pub default: Option<Verb>,
    pub rules: Vec<R>,
}

impl<R> Default for RuleSet<R> {
    fn default() -> Self {
        Self {
            default: None,
            rules: Vec::new(),
        }
    }
}

/// `permissions { … }` — how tool actions are gated: a top-level fallback
/// verb, path rules for the file tools, shell-pattern rules for `run_shell`,
/// and an optional tool check for the tools that have neither a path nor a
/// command line. The default (section absent everywhere) is [`Self::builtin`].
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionsConfig {
    /// The top-level bare verb; `None` falls back to `Ask`.
    pub default: Option<Verb>,

    /// `paths { … }` — rules matched against the canonicalized file path.
    pub paths: RuleSet<PathRule>,

    /// `shell-patterns { … }` — rules matched against `run_shell` commands.
    pub shell: RuleSet<ShellRule>,

    /// `shell-patterns { check … }` — decision checks run against a command
    /// before the verdict above is acted on. Empty by default: a check costs a
    /// model call per command, so it is opt-in.
    pub checks: Vec<ShellCheck>,

    /// `tool-check { … }` — a `choice` decision consulted about a generic tool
    /// call before the verdict above is acted on. `None` by default: a check
    /// costs a model call per tool call, so it is opt-in.
    pub tool_check: Option<ToolCheck>,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self::builtin()
    }
}

impl PermissionsConfig {
    /// The built-in permission baseline, which sits at the deepest end of the
    /// merged rule chain: ask all, allow the agent-owned and project metadata
    /// paths (.shuvarie/.shuvarie-dev, `.agents`, and the git and forge dot
    /// directories), allow inside the working directory except hidden files,
    /// and allow all shell commands. Its verbs apply when no config layer sets
    /// them.
    pub fn builtin() -> Self {
        // Hidden paths the agent keeps quiet access to: fully allowed,
        // including hidden entries inside them, ahead of the except-hidden
        // working-directory rule below.
        let allow = |path: &str| PathRule {
            verb: Verb::Allow,
            path: path.to_string(),
            except_hidden: false,
            exact: false,
            mode: Mode::Rw,
        };
        Self {
            default: Some(Verb::Ask),
            paths: RuleSet {
                default: None,
                rules: vec![
                    // The app's workspace dir (debug/release suffix baked in).
                    allow(WORKSPACE_DIR_NAME),
                    // Agent-owned skills (etc) at the workspace root.
                    allow(".agents"),
                    // Git metadata at the workspace root, and the
                    // forge/config directories: any subset may exist.
                    allow(".git"),
                    allow(".gitignore"),
                    allow(".gitattributes"),
                    allow(".gitmodules"),
                    allow(".github"),
                    allow(".gitlab"),
                    allow(".gitea"),
                    allow(".forgejo"),
                    PathRule {
                        verb: Verb::Allow,
                        path: ".".to_string(),
                        except_hidden: true,
                        exact: false,
                        mode: Mode::Rw,
                    },
                ],
            },
            shell: RuleSet {
                default: Some(Verb::Allow),
                rules: vec![],
            },
            checks: vec![],
            tool_check: None,
        }
    }
}

/// One `paths { … }` rule: `allow|ask|deny [props] "<path>"`. A rule node may
/// carry several path arguments, one rule per argument sharing the verb and
/// properties. Relative paths anchor at the working directory and `~` expands
/// to the home directory.
#[derive(Debug, Clone, PartialEq)]
pub struct PathRule {
    pub verb: Verb,
    pub path: String,

    /// Skip the rule when the matched path contains a hidden component below
    /// the rule path — workspace-root `.agents` and the app dir stay exempt.
    pub except_hidden: bool,

    /// `#true` matches the exact path only; the default covers the path and
    /// everything below it.
    pub exact: bool,

    /// `rw` (default) governs reads and writes alike; `ro` matches only read
    /// requests.
    pub mode: Mode,
}

/// Read/write scope of an `allow` path rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// The rule matches reads and writes.
    #[default]
    Rw,
    /// The rule matches only reads; writes skip it.
    Ro,
}

/// One `shell-patterns { … }` rule: `allow|ask|deny [props] "<pattern>"`. A
/// rule node may carry several pattern arguments, one rule per argument
/// sharing the verb and properties.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellRule {
    pub verb: Verb,
    pub pattern: String,

    /// How the pattern matches a command: `raw` (default) or `regex`.
    pub kind: ShellPatternKind,
}

/// How a shell pattern matches a command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShellPatternKind {
    /// Literal text, flanked by non-alphanumeric characters (or the string
    /// edges); multi-word patterns tolerate any whitespace runs.
    #[default]
    Raw,
    /// A regular expression, matched as written against the command line.
    Regex,
}

/// The `noul` probability at or above which a command reads as suspicious.
/// Deliberately explicit in config: the protocol returns a probability, not a
/// verdict, and where the line falls is policy.
pub const DEFAULT_CHECK_THRESHOLD: f64 = 0.5;

/// One `shell-patterns { check "…" { … } }` rule: commands matching the
/// patterns are put to a model before the permission verdict is acted on.
/// Written without patterns (`check-all`) the check covers every command.
///
/// A check can only ever tighten: it turns an `allow` into an `ask` and never
/// loosens an `ask` or a `deny`. An unusable answer follows `on_error`.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellCheck {
    /// Which model answers this check: a configured `decisions { … }` entry, or
    /// a `subagents { … }` worker.
    pub source: ShellCheckSource,

    /// The patterns whose commands are checked; empty means every command.
    pub patterns: Vec<String>,

    /// How the patterns match a command.
    pub kind: ShellPatternKind,

    /// What a failed, timed-out, or malformed answer means. Defaults to
    /// `Ask`: a check that could not run must not silently widen access.
    pub on_error: Verb,

    /// The `noul` probability at or above which the command is suspicious.
    /// Spelled for a [`ShellCheckSource::Decision`] check, whose answer is a
    /// probability; a worker answers in prose, so its check reads the line's
    /// verdict instead and this is unused.
    pub threshold: f64,
}

/// Which model answers a shell check: a configured `decisions { … }` entry or a
/// `subagents { … }` worker.
///
/// The two are different machinery — a decision is a System One question whose
/// `noul` answer is a probability, a worker is a one-turn completion whose
/// answer is prose — so the config says which one it means rather than leaving
/// it to be inferred from whether a name happens to be defined.
#[derive(Debug, Clone, PartialEq)]
pub enum ShellCheckSource {
    /// `decision "name"`: the `decisions { … }` entry this check asks. Must be a
    /// `noul` decision.
    Decision(String),

    /// `worker "name"`: the `subagents { … }` worker this check asks, resolved
    /// in the scene the command runs under. The worker reasons about the command
    /// with no tools over one turn, so a scene that does not define it cannot
    /// check and the check follows `on_error`.
    Worker(String),
}

impl ShellCheckSource {
    /// The name the check is written with, whichever kind it is.
    pub fn name(&self) -> &str {
        match self {
            Self::Decision(name) | Self::Worker(name) => name,
        }
    }

    /// Whether this asks a decision model (`decision "…"`) rather than a
    /// worker.
    pub fn is_decision(&self) -> bool {
        matches!(self, Self::Decision(_))
    }

    /// What to call this kind when reporting it to the user.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Decision(_) => "decision",
            Self::Worker(_) => "worker",
        }
    }
}

/// `permissions { tool-check { … } }`: a `choice` decision whose answer picks
/// the verb a tool call gets.
///
/// The check is consulted about a generic tool call — the seam every tool that
/// does not decide by path or shell text authorizes through — and can only ever
/// tighten: an `allow` the rules granted becomes the verb its answer maps to.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCheck {
    /// The `decisions { … }` entry this check asks. Must be a `choice` decision.
    pub decision: String,
    /// Option label -> verb, for the labels the config maps.
    pub rules: Vec<ToolChoiceRule>,
    /// What an answer that cannot be obtained, or names an unmapped option, means.
    pub on_error: Verb,
}

/// One `allow|ask|deny "label"` mapping of a [`ToolCheck`].
#[derive(Debug, Clone, PartialEq)]
pub struct ToolChoiceRule {
    pub verb: Verb,
    pub label: String,
}

#[cfg(test)]
mod tests;
