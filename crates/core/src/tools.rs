pub mod codemode;
mod decide;
mod delete_file;
#[cfg(test)]
mod e2e_tests;
mod edit_file;
mod glob;
pub mod goal;
mod grep;
mod list_dir;
mod lsp;
mod mcp_tool;
mod question;
mod read_file;
mod run_shell;
mod skill;
mod stdio;
pub mod todos;
mod web_search;
mod webfetch;
mod write_file;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use shuvarie_llm::{
    DiffLine, DiffLineKind, DynamicTool, FileChange, Tool, ToolContext, ToolExecutionError,
    ToolOutput,
};

use crate::Skills;
use crate::WebSearchConfig;
use crate::lsp_manager::SharedManager;
use crate::passphrase::PassphraseGate;
use crate::permissions::Access;
use crate::question::QuestionGate;
use crate::scenes::ToolScene;
use crate::shell::Shell;

use decide::Decide;
use edit_file::EditFile;
use glob::Glob;
use grep::Grep;
use list_dir::ListDir;
use lsp::Lsp;
use mcp_tool::McpTool;
use question::Question;
use read_file::ReadFile;
use run_shell::RunShell;
use skill::SkillTool;
use stdio::StdioTool;
use web_search::WebSearch;

use crate::attachments::AttachmentSettings;
use webfetch::WebFetch;
use write_file::WriteFile;

use delete_file::DeleteFile;

pub(crate) use run_shell::run_shell_command;
pub use run_shell::{ShellChunk, ShellOutputTx};

const DEFAULT_TIMEOUT_SECS: u64 = 30;

type ReadKey = (String, Option<u64>, Option<u64>);

/// Builds one roster tool under the scene: disabled tools are skipped, and a
/// scene `ask` on a tool that does not authorize through the permission
/// engine wraps the call in a confirmation prompt (the gated tools get the
/// same overlay through `Access::for_tool` instead). `gated` marks tools
/// whose calls authorize via `Access`.
fn scene_tool<T>(
    name: &str,
    scene: &ToolScene,
    access: &Access,
    gated: bool,
    build: impl FnOnce(Access) -> T,
) -> Option<DynamicTool>
where
    T: Tool<Args = serde_json::Value, Output = ToolOutput, Error = ToolExecutionError> + 'static,
{
    if !scene.allows(name) {
        return None;
    }
    let access = access.for_tool(name, scene);
    let ask_reason = (!gated)
        .then(|| access.scene_ask_reason().map(str::to_string))
        .flatten();
    let tool = build(access.clone());
    if let Some(reason) = ask_reason {
        let tool = Arc::new(tool);
        Some(DynamicTool::new_with_context(
            shuvarie_llm::tool_name(name),
            tool.description(),
            tool.parameters(),
            move |ctx, args| {
                let tool = Arc::clone(&tool);
                let access = access.clone();
                let reason = reason.to_string();
                Box::pin(async move {
                    if let Err(err) = access.confirm_scene(&reason).await {
                        return Err(ToolExecutionError::other(err));
                    }
                    tool.call(ctx, args).await
                })
            },
        ))
    } else {
        Some(shuvarie_llm::into_dynamic(name, tool))
    }
}

/// Per-turn dedupe cache for `read_file` tracks namespaced
/// `(path, offset, limit)` keys that have already been returned to the model this turn, plus a set of all
/// paths read this turn (any range) used by `write_file`'s read-first check
/// for overwrites. Repeated identical reads get a short note instead of
/// re-sending file content, which keeps the agent loop from blowing up the
/// context by re-reading the same large file.
#[derive(Clone, Default)]
pub struct ReadCache {
    seen: Arc<Mutex<std::collections::HashSet<ReadKey>>>,
    read_paths: Arc<Mutex<std::collections::HashSet<String>>>,
}

impl ReadCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if this exact `(path, offset, limit)` was already read
    /// this turn, otherwise records it and returns `false`.
    fn mark(&self, path: &str, offset: Option<u64>, limit: Option<u64>) -> bool {
        self.mark_key(format!("file::{path}"), path, offset, limit)
    }

    /// Rich-content variant (documents converted to markdown, images): keys
    /// are namespaced so a converted read (e.g. csv) and a plain text read of
    /// the same path never dedupe against each other, while both count as
    /// "the path was read" for `write_file`'s read-first check.
    fn mark_document(&self, path: &str, offset: Option<u64>, limit: Option<u64>) -> bool {
        self.mark_key(format!("document::{path}"), path, offset, limit)
    }

    fn mark_key(&self, key: String, path: &str, offset: Option<u64>, limit: Option<u64>) -> bool {
        let mut seen = self.seen.lock().unwrap();
        let fresh = seen.insert((key, offset, limit));
        if fresh {
            self.read_paths.lock().unwrap().insert(path.to_string());
        }
        !fresh
    }

    /// Returns `true` if the path was read (any range) earlier this turn.
    pub(crate) fn was_read(&self, path: &str) -> bool {
        self.read_paths.lock().unwrap().contains(path)
    }
}

/// Per-target-file mutation locks shared by `write_file`, `edit_file`, and
/// `apply_patch`, so worker agents and the manager never interleave
/// read-modify-write spans on the same file. Different files stay parallel.
#[derive(Clone, Default)]
pub struct FileLocks {
    locks: Arc<tokio::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>>,
}

impl FileLocks {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) async fn lock(&self, path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
        let entry = self
            .locks
            .lock()
            .await
            .entry(path.to_owned())
            .or_default()
            .clone();
        entry.lock_owned().await
    }
}

/// One progress report a running tool streams to the core task the moment it
/// happens — before the call returns. The edit tools may still wait (bounded)
/// for the language server's diagnostics after writing; streaming the change
/// lets the TUI show the diff right away instead of holding it behind that
/// wait, and streaming the wait lets its block show what the call is blocked
/// on.
#[derive(Debug, Clone)]
pub enum ToolProgress {
    /// The call wrote its change.
    FileChange(FileChange),
    /// The call is blocked waiting on something external, named by the
    /// string (e.g. `LSP diagnostics`).
    Waiting(String),
}

/// One [`ToolProgress`] report, tagged with the call it belongs to.
#[derive(Clone)]
pub struct ToolProgressChunk {
    /// The subagent spawn the progress happened under (`None` for the main
    /// agent's own calls).
    pub parent: Option<String>,
    /// The agent-facing tool name (the fallback block match, and the name the
    /// core reports the progress under).
    pub tool: String,
    /// The provider call id that ties the progress to its own block while the
    /// call is still running.
    pub call_id: String,
    pub progress: ToolProgress,
}

/// Bounded channel sender carrying live tool progress (file changes, waits)
/// from the tools to the core task, mirroring [`ShellOutputTx`] for shell
/// output. Each clone is tagged with the owning subagent spawn so a
/// subagent's progress lands in its own block.
#[derive(Clone)]
pub struct ToolProgressTx {
    tx: tokio::sync::mpsc::Sender<ToolProgressChunk>,
    parent: Option<String>,
}

impl ToolProgressTx {
    pub fn new(tx: tokio::sync::mpsc::Sender<ToolProgressChunk>) -> Self {
        Self { tx, parent: None }
    }

    /// The same sender tagged with the subagent spawn the call runs under.
    pub fn tagged(&self, parent: &str) -> Self {
        Self {
            tx: self.tx.clone(),
            parent: Some(parent.to_string()),
        }
    }

    /// Report a change for the call `ctx` serves.
    pub(crate) fn report_file_change(
        &self,
        tool: &str,
        ctx: &ToolContext,
        file_change: FileChange,
    ) {
        self.send(tool, ctx, ToolProgress::FileChange(file_change));
    }

    /// Report that the call `ctx` serves is blocked waiting for
    /// `waiting_for`, so its block can show what it is waiting on.
    pub(crate) fn report_waiting(&self, tool: &str, ctx: &ToolContext, waiting_for: &str) {
        self.send(tool, ctx, ToolProgress::Waiting(waiting_for.to_string()));
    }

    /// A call outside rig's dispatch (a codemode script's nested call, a
    /// direct test call) carries no call id and has no block of its own to
    /// draw the progress in, so it reports nothing; the final tool result
    /// still carries the change. Delivery never blocks the tool: a full
    /// channel (the core task wedged) drops the update rather than stalling
    /// the write.
    fn send(&self, tool: &str, ctx: &ToolContext, progress: ToolProgress) {
        let Some(call_id) = ctx
            .get::<shuvarie_llm::CallId>()
            .ok()
            .flatten()
            .map(|id| id.to_string())
        else {
            return;
        };
        let _ = self.tx.try_send(ToolProgressChunk {
            parent: self.parent.clone(),
            tool: tool.to_string(),
            call_id,
            progress,
        });
    }
}

pub(crate) fn arg_value(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing string argument '{key}'"))
}

/// A search hit's path as the caller sees it: prefixed with the search root as
/// it was given (`"."` keeps workspace-relative paths), so a returned path can
/// be handed straight back to `read_file` or `edit_file`.
pub(crate) fn display_path(rel: &str, display_root: &str) -> String {
    if rel.is_empty() {
        display_root.to_string()
    } else if display_root == "." {
        rel.to_string()
    } else {
        Path::new(display_root)
            .join(rel)
            .to_string_lossy()
            .into_owned()
    }
}

pub(crate) fn compute_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let diff = similar::TextDiff::from_lines(old, new);
    let mut options = similar::InlineChangeOptions::new();
    options.mode(similar::InlineChangeMode::UnicodeWords);
    let mut lines: Vec<DiffLine> = Vec::new();
    for group in diff.grouped_ops(3) {
        if !lines.is_empty() {
            lines.push(DiffLine {
                kind: DiffLineKind::Ellipsis,
                old_line: None,
                new_line: None,
                text: String::new(),
                edits: Vec::new(),
            });
        }
        for op in group {
            for change in diff.iter_inline_changes_with_options(&op, options) {
                let (kind, old_line, new_line) = match change.tag() {
                    similar::ChangeTag::Delete => (DiffLineKind::Remove, change.old_index(), None),
                    similar::ChangeTag::Insert => (DiffLineKind::Add, None, change.new_index()),
                    similar::ChangeTag::Equal => (
                        DiffLineKind::Context,
                        change.old_index(),
                        change.new_index(),
                    ),
                };
                let old_line = old_line.map(|i| i as u64 + 1);
                let new_line = new_line.map(|i| i as u64 + 1);
                let mut text = String::new();
                let mut edits = Vec::new();
                for &(emphasized, value) in change.values() {
                    let start = text.len() as u32;
                    text.push_str(value);
                    if emphasized {
                        edits.push((start, text.len() as u32));
                    }
                }
                let trimmed = text.trim_end_matches(['\r', '\n']).len() as u32;
                edits.retain_mut(|(start, end)| {
                    *end = (*end).min(trimmed);
                    *start < *end
                });
                lines.push(DiffLine {
                    kind,
                    old_line,
                    new_line,
                    text,
                    edits,
                });
            }
        }
    }
    lines
}

#[allow(clippy::too_many_arguments)]
pub fn all_tools(
    lsp: SharedManager,
    locks: FileLocks,
    progress: ToolProgressTx,
    read_cache: ReadCache,
    max_output_chars: usize,
    max_output_bytes: usize,
    // The `question` tool's gate; `None` in headless (`run`) mode, where the
    // tool is dropped from the roster so the model never sees it.
    question_gate: Option<QuestionGate>,
    // The GPG loopback passphrase gate for `run_shell`; `None` in headless mode
    // (or when the caller has no TUI to show the prompt).
    passphrase_gate: Option<PassphraseGate>,
    access: Access,
    shell_tx: ShellOutputTx,
    shell: Shell,
    todo_state: todos::TodoState,
    scene: &ToolScene,
    web_search: Option<&WebSearchConfig>,
    settings: &AttachmentSettings,
    accepts_tool_images: bool,
    skills: &Skills,
    stdio_tools: &std::collections::BTreeMap<String, shuvarie_config::StdioToolConfig>,
    mcp_manager: Option<&shuvarie_mcp::SharedMcpManager>,
    mcp_roster: &std::collections::BTreeMap<String, shuvarie_mcp::McpToolMap>,
    // `Some` while a `/goal` is active for this turn: the `goal` tool is
    // offered so the agent can close or inspect it (its stop hook keeps the
    // turn running until then).
    goal: Option<goal::GoalContext>,
    // `Some` when codemode is enabled for this turn: the roster the scripts
    // may call is exactly the roster assembled above.
    codemode: Option<codemode::Wiring>,
) -> Vec<DynamicTool> {
    let mut tools = Vec::new();
    tools.extend(scene_tool("read_file", scene, &access, true, |access| {
        ReadFile::new(
            read_cache.clone(),
            max_output_chars,
            max_output_bytes,
            access,
            settings.clone(),
            accepts_tool_images,
        )
    }));
    tools.extend(scene_tool("write_file", scene, &access, true, |access| {
        WriteFile::new(read_cache.clone(), Some(lsp.clone()), locks.clone(), access)
            .with_progress(progress.clone())
    }));
    tools.extend(scene_tool("edit_file", scene, &access, true, |access| {
        EditFile::new(Some(lsp.clone()), locks.clone(), access).with_progress(progress.clone())
    }));
    tools.extend(scene_tool("apply_patch", scene, &access, true, |access| {
        crate::apply_patch::ApplyPatch::new(Some(lsp.clone()), locks.clone(), access)
            .with_progress(progress.clone())
    }));
    tools.extend(scene_tool("delete_file", scene, &access, true, |access| {
        DeleteFile::new(Some(lsp.clone()), locks.clone(), access)
    }));
    tools.extend(scene_tool("run_shell", scene, &access, true, |access| {
        RunShell::new(
            shell_tx.clone(),
            shell.clone(),
            access,
            passphrase_gate.clone(),
        )
    }));
    tools.extend(scene_tool("list_dir", scene, &access, true, |access| {
        ListDir::new(access)
    }));
    tools.extend(scene_tool("grep", scene, &access, true, |access| {
        Grep::new(access)
    }));
    tools.extend(scene_tool("glob", scene, &access, true, |access| {
        Glob::new(access)
    }));
    if !skills.is_empty() {
        tools.extend(scene_tool(
            SkillTool::NAME,
            scene,
            &access,
            false,
            |_access| SkillTool::new(skills.clone(), max_output_chars),
        ));
    }
    tools.extend(scene_tool("lsp", scene, &access, false, |access| {
        Lsp::new(lsp.clone(), access)
    }));
    tools.extend(scene_tool("webfetch", scene, &access, false, |_access| {
        WebFetch::new(max_output_chars)
    }));
    if let Some(question_gate) = question_gate {
        tools.extend(scene_tool("question", scene, &access, false, |_access| {
            Question::new(question_gate)
        }));
    }
    // The `decide` tool consults a decision model the config defines. It is
    // offered only when decision models are enabled and at least one decision
    // exists: naming a defined decision is its whole interface, so there is
    // nothing to offer otherwise.
    if let Some(decisions) = access.decisions()
        && decisions.is_enabled()
        && !decisions.definitions().is_empty()
    {
        let decisions = Arc::clone(decisions);
        // Gated: the call authorizes through the permission engine, which is
        // also where the configured `tool-check` tightens it.
        tools.extend(scene_tool("decide", scene, &access, true, |access| {
            Decide::new(decisions, access)
        }));
    }
    tools.extend(scene_tool(
        todos::Todo::NAME,
        scene,
        &access,
        false,
        |_access| todos::Todo::new(todo_state),
    ));
    if let Some(goal) = goal {
        tools.extend(scene_tool(
            goal::TOOL_NAME,
            scene,
            &access,
            false,
            |_access| goal::GoalTool::new(goal),
        ));
    }
    if let Some(config) = web_search {
        tools.extend(scene_tool(
            WebSearch::NAME,
            scene,
            &access,
            false,
            |_access| WebSearch::new(config, max_output_chars),
        ));
    }
    // Configured one-shot subprocess tools: each config entry is its own
    // tool, named as in config. Gated: calls authorize through the
    // permission engine (ask by default, session-grantable by name).
    for (name, config) in stdio_tools {
        tools.extend(scene_tool(name, scene, &access, true, |access| {
            StdioTool::new(name.clone(), config, max_output_chars, access)
        }));
    }
    // MCP server tools: the roster snapshot (composite name → descriptor per
    // server) was taken from the manager before the turn; calls route through
    // the shared manager. Gated like the stdio tools.
    if let Some(manager) = mcp_manager {
        for (server, roster) in mcp_roster {
            for (composite, info) in roster {
                tools.extend(scene_tool(composite, scene, &access, true, |access| {
                    McpTool::new(
                        manager.clone(),
                        server.clone(),
                        info.clone(),
                        max_output_chars,
                        access,
                    )
                }));
            }
        }
    }
    match codemode {
        Some(wiring) => codemode::install(
            tools,
            &wiring,
            mcp_roster,
            stdio_tools,
            max_output_chars,
            &access,
        ),
        None => tools,
    }
}

/// The roster a subagent spawn runs with: the scene's working tools — reads,
/// edits, search, and the shell — with no manager-only tool (`question`,
/// `todo`) and no `subagent` (subagents never spawn their own). Per-spawn
/// fresh: a spawn gets its own read cache, and `shell_tx` is tagged with the
/// spawn's id so its streamed shell output resolves to that spawn.
#[allow(clippy::too_many_arguments)]
pub fn subagent_tools(
    lsp: SharedManager,
    locks: FileLocks,
    progress: ToolProgressTx,
    max_output_chars: usize,
    max_output_bytes: usize,
    access: Access,
    scene: &ToolScene,
    web_search: Option<&WebSearchConfig>,
    settings: &AttachmentSettings,
    accepts_tool_images: bool,
    skills: &Skills,
    shell_tx: ShellOutputTx,
    shell: Shell,
    passphrase_gate: Option<PassphraseGate>,
) -> Vec<DynamicTool> {
    let read_cache = ReadCache::new();
    let mut tools = Vec::new();
    tools.extend(scene_tool("read_file", scene, &access, true, |access| {
        ReadFile::new(
            read_cache.clone(),
            max_output_chars,
            max_output_bytes,
            access,
            settings.clone(),
            accepts_tool_images,
        )
    }));
    tools.extend(scene_tool("write_file", scene, &access, true, |access| {
        WriteFile::new(read_cache.clone(), Some(lsp.clone()), locks.clone(), access)
            .with_progress(progress.clone())
    }));
    tools.extend(scene_tool("edit_file", scene, &access, true, |access| {
        EditFile::new(Some(lsp.clone()), locks.clone(), access).with_progress(progress.clone())
    }));
    tools.extend(scene_tool("apply_patch", scene, &access, true, |access| {
        crate::apply_patch::ApplyPatch::new(Some(lsp.clone()), locks.clone(), access)
            .with_progress(progress.clone())
    }));
    tools.extend(scene_tool("delete_file", scene, &access, true, |access| {
        DeleteFile::new(Some(lsp.clone()), locks.clone(), access)
    }));
    tools.extend(scene_tool("run_shell", scene, &access, true, |access| {
        RunShell::new(
            shell_tx.clone(),
            shell.clone(),
            access,
            passphrase_gate.clone(),
        )
    }));
    tools.extend(scene_tool("list_dir", scene, &access, true, |access| {
        ListDir::new(access)
    }));
    tools.extend(scene_tool("grep", scene, &access, true, |access| {
        Grep::new(access)
    }));
    tools.extend(scene_tool("glob", scene, &access, true, |access| {
        Glob::new(access)
    }));
    if !skills.is_empty() {
        tools.extend(scene_tool(
            SkillTool::NAME,
            scene,
            &access,
            false,
            |_access| SkillTool::new(skills.clone(), max_output_chars),
        ));
    }
    tools.extend(scene_tool("lsp", scene, &access, false, |access| {
        Lsp::new(lsp.clone(), access)
    }));
    tools.extend(scene_tool("webfetch", scene, &access, false, |_access| {
        WebFetch::new(max_output_chars)
    }));
    if let Some(config) = web_search {
        tools.extend(scene_tool(
            WebSearch::NAME,
            scene,
            &access,
            false,
            |_access| WebSearch::new(config, max_output_chars),
        ));
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::{resolve_read_at, resolve_write_at, resolve_write_in_at};
    use shuvarie_config::{SceneToolVerb, SceneToolsConfig, ToolOverride};
    use tempfile::TempDir;

    /// The full roster built for one scene, as the core task does per turn.
    fn roster_with(skills: &Skills, scene: &ToolScene) -> Vec<String> {
        roster_for(crate::test_util::access(), skills, scene)
    }

    /// [`roster_with`] with an explicit access handle, for the rosters that
    /// depend on what the access carries (the decision service, ...).
    fn roster_for(access: Access, skills: &Skills, scene: &ToolScene) -> Vec<String> {
        roster_full(access, skills, scene, false)
    }

    /// The roster as the core task builds it, with `headless` dropping the
    /// `question` tool from the set (as `Command::SetHeadless` does).
    fn roster_full(
        access: Access,
        skills: &Skills,
        scene: &ToolScene,
        headless: bool,
    ) -> Vec<String> {
        let (question_tx, _question_rx) = tokio::sync::mpsc::channel(1);
        let (shell_tx, _shell_rx) = tokio::sync::mpsc::channel(1);
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::channel(1);
        let lsp = std::sync::Arc::new(tokio::sync::Mutex::new(shuvarie_lsp::LspManager::new(
            std::path::PathBuf::from("."),
            false,
            Default::default(),
        )));
        all_tools(
            lsp,
            FileLocks::new(),
            ToolProgressTx::new(progress_tx),
            ReadCache::new(),
            100,
            100,
            (!headless).then(|| QuestionGate::new(question_tx)),
            None,
            access,
            ShellOutputTx::new(shell_tx),
            crate::shell::resolve(None).shell,
            todos::TodoState::from_records(&[]),
            scene,
            None,
            &Default::default(),
            true,
            skills,
            &Default::default(),
            None,
            &Default::default(),
            // No goal is active in a roster listing; the `goal` tool is a
            // turn's, offered only while a goal is.
            None,
            // The roster listing is about what the model is offered, and
            // codemode's own wiring is a turn's, not a listing's.
            None,
        )
        .into_iter()
        .map(|tool| tool.name().to_string())
        .collect()
    }

    fn roster(scene: &ToolScene) -> Vec<String> {
        roster_with(&Skills::default(), scene)
    }

    #[test]
    fn the_default_scene_builds_every_tool() {
        let names = roster(&ToolScene::default());
        for expected in [
            "read_file",
            "write_file",
            "edit_file",
            "apply_patch",
            "delete_file",
            "run_shell",
            "list_dir",
            "grep",
            "glob",
            "lsp",
            "webfetch",
            "question",
            "todo",
        ] {
            assert!(
                names.contains(&expected.into()),
                "missing {expected}: {names:?}"
            );
        }
    }

    #[test]
    fn headless_drops_the_question_tool() {
        let names = roster_full(
            crate::test_util::access(),
            &Skills::default(),
            &ToolScene::default(),
            true,
        );
        assert!(!names.contains(&"question".into()), "{names:?}");
        // Every other tool is unaffected.
        assert!(names.contains(&"read_file".into()), "{names:?}");
        assert!(names.contains(&"todo".into()), "{names:?}");
    }

    #[test]
    fn disable_all_leaves_only_reenabled_tools() {
        let mut tools = SceneToolsConfig {
            verb: Some(SceneToolVerb::DisableAll),
            ..SceneToolsConfig::default()
        };
        tools.tools.insert(
            "read_file".into(),
            ToolOverride {
                disabled: Some(false),
                ask: None,
            },
        );
        let names = roster(&ToolScene::build(Some(&tools)));
        assert_eq!(names, vec!["read_file".to_string()]);
    }

    #[test]
    fn disable_all_with_no_reenabled_tools_builds_an_empty_roster() {
        let tools = SceneToolsConfig {
            verb: Some(SceneToolVerb::DisableAll),
            ..SceneToolsConfig::default()
        };
        let names = roster(&ToolScene::build(Some(&tools)));
        assert!(names.is_empty(), "roster: {names:?}");
    }

    #[test]
    fn the_decide_tool_enters_the_roster_only_with_defined_decisions() {
        // No decision service attached: there is nothing for the tool to
        // consult, so it is not offered at all.
        let names = roster(&ToolScene::default());
        assert!(!names.contains(&"decide".into()), "roster: {names:?}");

        let access = crate::test_util::access().with_decisions(std::sync::Arc::new(
            crate::decisions::Decisions::build(&decisions_config(true), &Default::default()),
        ));
        let names = roster_for(access, &Skills::default(), &ToolScene::default());
        assert!(names.contains(&"decide".into()), "roster: {names:?}");

        // Enabled but with no decision defined: naming one is the tool's whole
        // interface, so there is nothing to offer.
        let access = crate::test_util::access().with_decisions(std::sync::Arc::new(
            crate::decisions::Decisions::build(&decisions_config(false), &Default::default()),
        ));
        let names = roster_for(access, &Skills::default(), &ToolScene::default());
        assert!(!names.contains(&"decide".into()), "roster: {names:?}");
    }

    /// A config whose `decisions` section defines one decision; `define` also
    /// turns the feature on (it is off by default, so nothing else would be
    /// compiled).
    fn decisions_config(define: bool) -> shuvarie_config::Config {
        let mut config = shuvarie_config::Config {
            decisions: shuvarie_config::DecisionsConfig {
                disabled: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        if define {
            config.decisions.decisions.insert(
                "risk".to_string(),
                shuvarie_config::DecisionConfig {
                    kind: shuvarie_config::DecisionType::Noul,
                    instructions: "Does this call carry a risk?".to_string(),
                    yes: None,
                    no: None,
                    options: Vec::new(),
                    levels: Vec::new(),
                },
            );
        }
        config
    }

    #[test]
    fn skill_tool_enters_the_roster_only_with_skills() {
        let mut skills = Skills::default();
        skills.skills.push(crate::Skill {
            name: "demo".into(),
            description: "d".into(),
            tags: vec![],
            category: None,
            path: std::path::PathBuf::from("."),
            global: false,
            disable_model_invocation: false,
            builtin: None,
        });
        let names = roster_with(&skills, &ToolScene::default());
        assert!(names.contains(&"skill".into()), "roster: {names:?}");
        assert!(!roster(&ToolScene::default()).contains(&"skill".into()));

        let mut tools = SceneToolsConfig {
            verb: Some(SceneToolVerb::DisableAll),
            ..SceneToolsConfig::default()
        };
        tools.tools.insert(
            "skill".into(),
            ToolOverride {
                disabled: Some(false),
                ask: None,
            },
        );
        let names = roster_with(&skills, &ToolScene::build(Some(&tools)));
        assert_eq!(names, vec!["skill".to_string()]);
    }

    #[test]
    fn diff_computes_line_numbers_and_ellipsis() {
        let old = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";
        let new = "one\ntwo\nTHREE\nfour\nfive\nsix\nseven\neight\nnine\nten\n";
        let diff = compute_diff(old, new);
        assert!(diff.iter().any(|l| l.kind == DiffLineKind::Remove));
        assert!(diff.iter().any(|l| l.kind == DiffLineKind::Add));
        let remove = diff
            .iter()
            .find(|l| l.kind == DiffLineKind::Remove)
            .unwrap();
        assert_eq!(remove.old_line, Some(3));
        assert_eq!(remove.text, "three\n");
        let add = diff.iter().find(|l| l.kind == DiffLineKind::Add).unwrap();
        assert_eq!(add.new_line, Some(3));
        assert_eq!(add.text, "THREE\n");
    }

    #[test]
    fn diff_inserts_ellipsis_between_hunks() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl\n";
        let new = "A\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nL\n";
        let diff = compute_diff(old, new);
        assert!(diff.iter().any(|l| l.kind == DiffLineKind::Ellipsis));
    }

    #[test]
    fn diff_marks_partial_edits() {
        let lines = compute_diff("let value = compute(x);\n", "let value = compute(y);\n");
        assert_eq!(
            (lines[0].kind, lines[1].kind),
            (DiffLineKind::Remove, DiffLineKind::Add)
        );
        assert_eq!(
            lines[0].edits, lines[1].edits,
            "paired rows emphasize the same run"
        );
        let (start, end) = lines[0].edits[0];
        assert_eq!(&lines[0].text[start as usize..end as usize], "x");
        assert_eq!(&lines[1].text[start as usize..end as usize], "y");
        assert!(
            (end as usize) <= lines[0].text.trim_end_matches(['\r', '\n']).len(),
            "ranges must exclude the row break"
        );

        let lines = compute_diff("x\n", "x\ny\n");
        assert!(
            lines.iter().all(|line| line.edits.is_empty()),
            "unpaired rows stay unemphasized: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tilde_paths_expand() {
        let home = TempDir::new().unwrap();
        std::fs::write(home.path().join("homefile.txt"), "x").unwrap();
        let abs = resolve_write_in_at(
            std::path::Path::new("/ws"),
            "~/homefile.txt",
            Some(home.path()),
        )
        .unwrap();
        assert_eq!(abs, home.path().join("homefile.txt"));
    }

    #[test]
    fn paths_resolve_against_the_given_root_not_the_process_cwd() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".git/config"), "x").unwrap();
        assert!(resolve_read_at(root.path(), ".git/config").is_ok());
        assert!(resolve_read_at(root.path(), ".").is_ok());
        assert!(resolve_write_at(root.path(), "src/f.txt").is_ok());

        // A `..` escape still resolves: the permission engine, not path
        // resolution, decides what may be touched.
        let outside = root
            .path()
            .join(format!("../shuvarie-outside-{}", std::process::id()));
        std::fs::write(&outside, "x").unwrap();
        let rel = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        assert!(resolve_read_at(root.path(), &rel).is_ok());
        assert!(resolve_write_at(root.path(), &rel).is_ok());
        let _ = std::fs::remove_file(&outside);

        // The process cwd plays no part in it: a relative name that exists
        // in another directory is only found under the root given.
        let other = TempDir::new().unwrap();
        std::fs::write(other.path().join("only-here.txt"), "x").unwrap();
        assert!(resolve_read_at(root.path(), "only-here.txt").is_err());
        assert!(resolve_read_at(other.path(), "only-here.txt").is_ok());
    }
}
