//! The subagent roster: one generic `subagent` tool the main agent spawns
//! subagents with, and the tool roster each spawn runs under.
//!
//! A subagent is spawned for any purpose: the main agent writes the complete
//! instruction, and the subagent runs a fresh conversation with the subagent
//! preamble and the scene's own tool roster (minus the manager-only tools —
//! `question`, `todo` — and minus `subagent` itself, so subagents never
//! spawn their own). Several spawns in one assistant reply run at the same
//! time: the tool declares itself `Unbounded` to rig, so it never waits for a
//! batch slot.

use std::sync::Arc;

use shuvarie_llm::ProviderClient;
use shuvarie_llm::TokenUsage;

use crate::Skills;
use crate::WebSearchConfig;
use crate::lsp_manager::SharedManager;
use crate::passphrase::PassphraseGate;
use crate::scenes::Scene;
use crate::shell::Shell;
use crate::tools::{self, FileLocks, ShellOutputTx, ToolProgressTx};

/// What the main agent sees as the `subagent` tool's description.
pub const SUBAGENT_DESCRIPTION: &str = "Spawn a subagent: a fresh agent with its own conversation and the \
workspace tools (read, edit, search, shell) that carries out one self-contained instruction and reports \
back. The subagent cannot see this conversation, does not remember any other subagent run, and cannot \
spawn subagents. Give it a complete brief — what to do, the context and constraints it needs, and what \
to report — plus a short title naming the spawn the user sees in the UI, and spawn as many as the work \
needs: several `subagent` calls in one reply run at the same time. Pass `worktree` `\"fork\"` to isolate \
the spawn in its own git worktree forked from the current state (its changes are applied back \
automatically when it finishes); the default `\"share\"` runs it in your workspace.";

/// The subagent's system prompt.
pub const SUBAGENT_PREAMBLE: &str = "You are a subagent for Shuvarie, an agentic coding assistant. \
You receive one self-contained instruction from the main agent: carry it out with your tools where \
they help, and finish with a concise report of what you did and found. You cannot see the main \
conversation, you get no follow-up, and you cannot spawn subagents of your own.";

/// The subagent roster built for one turn: the generic tool (absent when the
/// scene switched subagents off) plus the usage its runs accumulate.
pub struct SubagentSet {
    pub subagent: Option<shuvarie_llm::SubagentTool>,
    pub usage: Arc<std::sync::Mutex<TokenUsage>>,
}

/// Builds the turn's subagent tool. `subagents { disabled }` in the scene
/// removes it (`None`: the main agent cannot spawn). Each spawn's tool roster
/// is the scene's own roster restricted to the working tools — reads, edits,
/// search, shell — still gated by the scene's per-tool overrides (`disable-all`
/// or a disabled `run_shell` keeps the subagent from them too), and rebuilt per
/// spawn so its shells tag their streamed output with the spawn's id.
///
/// `model` is the model every spawn runs on: the `active` block's
/// `subagent-model` when one is configured, else the turn's own model (see
/// [`shuvarie_config::Active::subagent_model`]). `context_budget` is sized for
/// that model. Every spawn streams on `client`, the turn's own connection.
#[allow(clippy::too_many_arguments)]
pub fn build_subagent(
    client: ProviderClient,
    model: &str,
    lsp: SharedManager,
    locks: FileLocks,
    progress: ToolProgressTx,
    worker_max_turns: usize,
    max_output_chars: usize,
    max_output_bytes: usize,
    context_budget: Option<shuvarie_llm::ContextBudget>,
    shell_tx: ShellOutputTx,
    shell: Shell,
    access: crate::permissions::Access,
    passphrase_gate: Option<PassphraseGate>,
    scene: &Scene,
    web_search: Option<&WebSearchConfig>,
    settings: &crate::attachments::AttachmentSettings,
    accepts_tool_images: bool,
    skills: &Skills,
) -> SubagentSet {
    let usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    if scene
        .subagents()
        .is_some_and(|subagents| subagents.disabled)
    {
        return SubagentSet {
            subagent: None,
            usage,
        };
    }
    let tool_scene = scene.tools();
    let web_search = web_search.cloned();
    let settings = settings.clone();
    let skills = skills.clone();
    let factory: shuvarie_llm::SubagentTools =
        Arc::new(move |request: shuvarie_llm::SpawnRequest| {
            // Clone the shared handles per spawn: this factory is `Fn` and several
            // spawns in one reply prepare at the same time.
            let lsp = lsp.clone();
            let locks = locks.clone();
            let progress = progress.clone();
            let shell_tx = shell_tx.clone();
            let shell = shell.clone();
            let access = access.clone();
            let passphrase_gate = passphrase_gate.clone();
            let tool_scene = tool_scene.clone();
            let web_search = web_search.clone();
            let settings = settings.clone();
            let skills = skills.clone();
            Box::pin(async move {
                let parent = request.parent.clone();
                match request.worktree {
                    shuvarie_llm::WorktreeMode::Share => {
                        let tools = tools::subagent_tools(
                            lsp,
                            locks,
                            progress.tagged(&parent),
                            max_output_chars,
                            max_output_bytes,
                            access,
                            &tool_scene,
                            web_search.as_ref(),
                            &settings,
                            accepts_tool_images,
                            &skills,
                            shell_tx.tagged(&parent),
                            shell,
                            passphrase_gate,
                        );
                        Ok(shuvarie_llm::PreparedSpawn {
                            tools,
                            preamble_suffix: None,
                            finish: None,
                        })
                    }
                    shuvarie_llm::WorktreeMode::Fork => {
                        let caller_root = access.workspace_root().to_path_buf();
                        let label = fork_label();
                        let fork_root = caller_root.clone();
                        let checkout = tokio::task::spawn_blocking(move || {
                            crate::worktree::fork(&fork_root, &label)
                        })
                        .await
                        .map_err(|e| format!("worktree fork task failed: {e}"))??;
                        let fork_access = match access.with_workspace_root(&checkout.agent_root) {
                            Ok(fork_access) => fork_access,
                            Err(error) => {
                                let _ = crate::worktree::remove(&checkout, true);
                                return Err(error);
                            }
                        };
                        // A worktree-scoped LSP manager: diagnostics for the
                        // forked files come from the fork's own paths, and its
                        // servers stop with the fork.
                        let (enabled, specs) = {
                            let manager = lsp.lock().await;
                            (manager.enabled(), manager.specs().clone())
                        };
                        let fork_lsp: crate::lsp_manager::SharedManager =
                            Arc::new(tokio::sync::Mutex::new(shuvarie_lsp::LspManager::new(
                                checkout.agent_root.clone(),
                                enabled,
                                specs,
                            )));
                        let tools = tools::subagent_tools(
                            fork_lsp.clone(),
                            locks,
                            progress.tagged(&parent),
                            max_output_chars,
                            max_output_bytes,
                            fork_access,
                            &tool_scene,
                            web_search.as_ref(),
                            &settings,
                            accepts_tool_images,
                            &skills,
                            shell_tx.tagged(&parent),
                            shell,
                            passphrase_gate,
                        );
                        let preamble_suffix = worktree_preamble(&checkout);
                        let finish_checkout = checkout;
                        let finish: shuvarie_llm::SpawnFinish = Box::new(move |ok: bool| {
                            let checkout = finish_checkout;
                            let caller_root = caller_root.clone();
                            let lsp = fork_lsp.clone();
                            Box::pin(async move {
                                {
                                    let mut manager = lsp.lock().await;
                                    manager.shutdown_all().await;
                                }
                                tokio::task::spawn_blocking(move || {
                                    integrate_fork(&checkout, &caller_root, ok)
                                })
                                .await
                                .unwrap_or_else(|e| {
                                    format!("worktree integration task failed: {e}")
                                })
                            })
                        });
                        Ok(shuvarie_llm::PreparedSpawn {
                            tools,
                            preamble_suffix: Some(preamble_suffix),
                            finish: Some(finish),
                        })
                    }
                }
            })
        });
    let subagent = shuvarie_llm::SubagentTool::new(
        SUBAGENT_DESCRIPTION,
        SUBAGENT_PREAMBLE,
        client,
        model,
        factory,
        Arc::clone(&usage),
        worker_max_turns,
        context_budget,
    );
    SubagentSet {
        subagent: Some(subagent),
        usage,
    }
}

/// A short, collision-resistant label for a fork's branch and managed
/// worktree directory (`subagent-<label>`).
fn fork_label() -> String {
    let simple = uuid::Uuid::now_v7().simple().to_string();
    simple[..12].to_string()
}

/// The note appended to an isolated subagent's preamble: where it works and
/// what happens to its changes when it finishes.
fn worktree_preamble(checkout: &crate::worktree::WorktreeCheckout) -> String {
    let mut note = format!(
        "You are working in an isolated git worktree at `{}` (branch {}), forked from the \
         caller's current state. Make all your edits and run commands inside this directory. \
         When you finish, your changes are applied back to the caller's workspace automatically \
         — do not switch branches or remove the worktree.",
        checkout.agent_root.display(),
        checkout.branch.as_deref().unwrap_or("detached HEAD"),
    );
    if let Some(warning) = &checkout.warning {
        note.push_str(&format!("\nNote: {warning}."));
    }
    note
}

/// Finalizes a forked subagent: commits whatever the fork changed, and when
/// the spawn finished normally applies `snapshot..final` to the caller's
/// working tree and removes the worktree. On failure or conflict the
/// worktree and branch are kept and the returned note says where.
fn integrate_fork(
    checkout: &crate::worktree::WorktreeCheckout,
    caller_root: &std::path::Path,
    ok: bool,
) -> String {
    let branch = checkout.branch.as_deref().unwrap_or("detached HEAD");
    let committed = match crate::worktree::commit_all(checkout, "shuvarie subagent changes") {
        Ok(commit) => commit,
        Err(error) => {
            return format!(
                "Worktree: could not commit the subagent's changes ({error}); they remain in {} on branch {branch}.",
                checkout.agent_root.display()
            );
        }
    };
    // A subagent may have committed inside the fork itself, in which case
    // `commit_all` has nothing new to commit; HEAD still differs from the
    // snapshot, so compare commits rather than trusting the commit result.
    let new_commit = match committed {
        Some(commit) => commit,
        None => match crate::worktree::head(&checkout.workdir) {
            Ok(head) => head,
            Err(error) => {
                return format!(
                    "Worktree: could not read the subagent worktree's HEAD ({error}); changes \
                     remain at {} on branch {branch}.",
                    checkout.agent_root.display()
                );
            }
        },
    };
    let snapshot = checkout
        .snapshot
        .clone()
        .unwrap_or_else(|| new_commit.clone());
    if new_commit == snapshot {
        return match crate::worktree::remove(checkout, true) {
            Ok(()) => {
                "Worktree: the subagent made no file changes; the isolated worktree was removed."
                    .to_string()
            }
            Err(error) => format!(
                "Worktree: the subagent made no file changes; could not remove {}: {error}",
                checkout.workdir.display()
            ),
        };
    }
    if !ok {
        return format!(
            "Worktree: the subagent did not finish cleanly; its changes were committed on branch \
             {branch} and remain at {} (base {snapshot}, commit {new_commit}).",
            checkout.agent_root.display()
        );
    }
    let patch = match crate::worktree::diff_binary(&checkout.workdir, &snapshot, &new_commit) {
        Ok(patch) => patch,
        Err(error) => {
            return format!(
                "Worktree: could not compute the change set ({error}); the subagent's changes \
                 remain at {} on branch {branch} (base {snapshot}, commit {new_commit}).",
                checkout.agent_root.display()
            );
        }
    };
    let stat = crate::worktree::diffstat(&checkout.workdir, &snapshot, &new_commit);
    match crate::worktree::apply_patch(caller_root, &patch) {
        Ok(()) => {
            let _ = crate::worktree::remove(checkout, true);
            let mut note = format!("Worktree: changes applied to {}.", caller_root.display());
            if !stat.is_empty() {
                note.push('\n');
                note.push_str(&stat);
            }
            note
        }
        Err(error) => {
            let mut note = format!(
                "Worktree: changes could not be applied to {} automatically ({error}). They are \
                 committed on branch {branch} at {} (base {snapshot}, commit {new_commit}).",
                caller_root.display(),
                checkout.agent_root.display()
            );
            if !stat.is_empty() {
                note.push('\n');
                note.push_str(&stat);
            }
            note
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenes::Scene;
    use shuvarie_config::{SceneConfig, ScenesConfig, SubagentsConfig};
    use shuvarie_llm::ProviderKind;

    fn scene(name: &str, config: SceneConfig) -> Scene {
        let mut scenes = ScenesConfig::default();
        scenes.scenes.insert(name.to_string(), config);
        Scene::resolve(&scenes, Some(name))
    }

    fn build(scene: &Scene) -> SubagentSet {
        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::tools::ShellChunk>(4);
        let (progress_tx, _progress_rx) =
            tokio::sync::mpsc::channel::<crate::tools::ToolProgressChunk>(4);
        build_subagent(
            ProviderClient::build(
                ProviderKind::new(selune::ProviderType::Ollama, None),
                None,
                None,
            )
            .unwrap(),
            "test-model",
            std::sync::Arc::new(tokio::sync::Mutex::new(shuvarie_lsp::LspManager::new(
                std::path::PathBuf::from("."),
                false,
                Default::default(),
            ))),
            FileLocks::new(),
            ToolProgressTx::new(progress_tx),
            1,
            100,
            100,
            None,
            ShellOutputTx::new(tx),
            crate::shell::resolve(None).shell,
            crate::test_util::access(),
            None,
            scene,
            None,
            &crate::attachments::AttachmentSettings::default(),
            false,
            &Skills::default(),
        )
    }

    #[test]
    fn default_scene_builds_the_subagent_tool() {
        let set = build(&Scene::default());
        assert!(set.subagent.is_some());
    }

    #[test]
    fn subagents_disabled_removes_the_tool() {
        let scene = scene(
            "Solo",
            SceneConfig {
                subagents: SubagentsConfig {
                    disabled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert!(build(&scene).subagent.is_none());
    }

    #[test]
    fn the_subagent_declares_itself_unbounded() {
        use shuvarie_llm::{Tool, ToolContext};
        let set = build(&Scene::default());
        let tool = set.subagent.expect("subagent built");
        assert_eq!(
            tool.scheduling(),
            shuvarie_llm::Scheduling::Unbounded,
            "spawns run at the same time regardless of the batch's tool_concurrency"
        );
        // The instruction and the UI title are the whole interface, and both
        // are declared required to the model.
        let params = tool.parameters();
        assert_eq!(
            params["required"],
            serde_json::json!(["instruction", "title"])
        );
        // A call with no instruction is refused before any run starts.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let err = runtime
            .block_on(tool.call(&mut ToolContext::new(), serde_json::json!({})))
            .expect_err("missing instruction must fail");
        assert!(err.to_string().contains("instruction"), "{err}");
        let params = tool.parameters();
        assert_eq!(
            params["properties"]["worktree"]["enum"],
            serde_json::json!(["share", "fork"]),
            "the worktree parameter offers share/fork"
        );
        assert!(
            params["required"]
                .as_array()
                .is_some_and(|required| !required.iter().any(|v| v == "worktree")),
            "worktree is optional (defaults to share)"
        );
    }

    /// A temp git repository with one committed file, for the fork
    /// integration tests.
    fn git_repo(name: &str) -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix(&format!("shuvarie-agents-{name}-"))
            .tempdir()
            .unwrap();
        let path = dir.path();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(path)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "shuvarie"]);
        run(&["config", "user.email", "shuvarie@example.invalid"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("a.txt"), "one\n").unwrap();
        run(&["add", "--all"]);
        run(&["commit", "-qm", "init"]);
        dir
    }

    #[test]
    fn integrating_a_fork_applies_its_changes_and_removes_the_worktree() {
        let dir = git_repo("integrate");
        let root = dir.path().canonicalize().unwrap();
        let checkout = crate::worktree::fork(&root, "t1").unwrap();
        std::fs::write(checkout.agent_root.join("a.txt"), "two\n").unwrap();
        std::fs::write(checkout.agent_root.join("new.txt"), "new\n").unwrap();
        let note = integrate_fork(&checkout, &root, true);
        assert!(note.contains("changes applied to"), "{note}");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "two\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("new.txt")).unwrap(),
            "new\n"
        );
        assert!(!checkout.workdir.exists(), "the fork checkout is removed");
    }

    #[test]
    fn a_conflicting_fork_keeps_its_worktree_and_branch() {
        let dir = git_repo("conflict");
        let root = dir.path().canonicalize().unwrap();
        let checkout = crate::worktree::fork(&root, "t2").unwrap();
        std::fs::write(checkout.agent_root.join("a.txt"), "fork\n").unwrap();
        // The caller edits the same line while the fork is out.
        std::fs::write(root.join("a.txt"), "caller\n").unwrap();
        let note = integrate_fork(&checkout, &root, true);
        assert!(
            note.contains("could not be applied") && note.contains("branch"),
            "{note}"
        );
        assert!(checkout.workdir.exists(), "the fork is kept for inspection");
        // The caller's own file was not overwritten.
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "caller\n"
        );
    }

    #[test]
    fn a_failed_fork_keeps_its_changes_without_applying_them() {
        let dir = git_repo("failed");
        let root = dir.path().canonicalize().unwrap();
        let checkout = crate::worktree::fork(&root, "t3").unwrap();
        std::fs::write(checkout.agent_root.join("a.txt"), "partial\n").unwrap();
        let note = integrate_fork(&checkout, &root, false);
        assert!(note.contains("did not finish cleanly"), "{note}");
        assert!(checkout.workdir.exists());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "one\n",
            "a failed spawn's partial edits are not applied"
        );
    }

    /// A subagent that commits inside its fork still has those changes applied
    /// back: the change set is `snapshot..HEAD`, not only uncommitted work.
    #[test]
    fn integrating_a_fork_that_committed_itself_still_applies_its_changes() {
        let dir = git_repo("committed");
        let root = dir.path().canonicalize().unwrap();
        let checkout = crate::worktree::fork(&root, "t5").unwrap();
        std::fs::write(checkout.agent_root.join("a.txt"), "committed\n").unwrap();
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout.workdir)
            .args([
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qam",
                "inside fork",
            ])
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let note = integrate_fork(&checkout, &root, true);
        assert!(note.contains("changes applied to"), "{note}");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "committed\n"
        );
    }

    #[test]
    fn the_fork_preamble_names_the_worktree_and_branch() {
        let dir = git_repo("preamble");
        let root = dir.path().canonicalize().unwrap();
        let checkout = crate::worktree::fork(&root, "t4").unwrap();
        let text = worktree_preamble(&checkout);
        assert!(text.contains(&checkout.agent_root.display().to_string()));
        assert!(text.contains("shuvarie/subagent-t4"), "{text}");
    }
}
