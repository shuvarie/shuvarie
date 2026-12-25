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
needs: several `subagent` calls in one reply run at the same time.";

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
    let factory: shuvarie_llm::SubagentTools = Arc::new(move |parent: &str| {
        tools::subagent_tools(
            lsp.clone(),
            locks.clone(),
            progress.tagged(parent),
            max_output_chars,
            max_output_bytes,
            access.clone(),
            &tool_scene,
            web_search.as_ref(),
            &settings,
            accepts_tool_images,
            &skills,
            shell_tx.tagged(parent),
            shell.clone(),
            passphrase_gate.clone(),
        )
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
    }
}
