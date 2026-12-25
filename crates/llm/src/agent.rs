use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

use crate::TokenUsage;

use crate::ProviderClient;
use crate::stream::StreamItem;
use crate::tool::{Tool, ToolContext, ToolExecutionError, ToolOutput};

/// The model-facing name of the subagent tool: the main agent spawns a
/// subagent by calling it with an instruction. Every subagent spawn shares
/// this one tool; the spawn's identity is the id of the call that spawned it
/// (the parent call id its activity items carry), so parallel spawns stay
/// apart.
pub const SUBAGENT_TOOL_NAME: &str = "subagent";

/// Whether a subagent spawn shares the caller's workspace or runs in its own
/// isolated git worktree forked from the caller's current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WorktreeMode {
    /// Run in the caller's workspace (the default): edits land directly.
    #[default]
    Share,
    /// Run in an isolated linked worktree; its diff is applied back to the
    /// caller when the spawn finishes.
    Fork,
}

impl WorktreeMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "share" => Some(Self::Share),
            "fork" => Some(Self::Fork),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Share => "share",
            Self::Fork => "fork",
        }
    }
}

/// What the tool asks the core to prepare for one spawn: the spawn's id,
/// its UI title, and whether it wants an isolated worktree.
#[derive(Clone, Debug)]
pub struct SpawnRequest {
    /// The id of the call that spawned the subagent.
    pub parent: String,
    /// The short title the main agent passed (may be empty).
    pub title: String,
    /// Whether to share the caller's workspace or fork a worktree.
    pub worktree: WorktreeMode,
}

/// The result of a spawn's finalizer, run once after the worker returns:
/// `true` when the worker finished normally, `false` when it failed. The
/// returned note is appended to the tool result or error.
pub type SpawnFinish =
    Box<dyn FnOnce(bool) -> Pin<Box<dyn Future<Output = String> + Send>> + Send + Sync>;

/// One spawn's prepared roster: the tools the worker runs with, an optional
/// suffix appended to the subagent preamble (e.g. the worktree note), and an
/// optional finalizer run once the worker returns.
pub struct PreparedSpawn {
    pub tools: Vec<crate::DynamicTool>,
    pub preamble_suffix: Option<String>,
    pub finish: Option<SpawnFinish>,
}

/// Prepares the roster one subagent spawn runs with, given the spawn request
/// (its id — the roster's shells tag their streamed output with it — its
/// title, and its worktree mode). Async because a forked spawn creates a
/// worktree and a worktree-scoped LSP manager first.
pub type SubagentTools = Arc<
    dyn Fn(SpawnRequest) -> Pin<Box<dyn Future<Output = Result<PreparedSpawn, String>> + Send>>
        + Send
        + Sync,
>;

/// The process-wide fallback id counter, used only when a call reaches the
/// tool outside rig's dispatch (a direct `call` in a test), where no call id
/// was installed in the tool context.
static LOCAL_SPAWN_SEQ: AtomicU64 = AtomicU64::new(1);

fn local_spawn_id() -> String {
    format!(
        "subagent-{}",
        LOCAL_SPAWN_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// The generic subagent tool: one dynamic tool the main agent calls with a
/// self-contained instruction and a short title, whatever the purpose. Each
/// call runs a nested agent with the subagent preamble and a fresh conversation,
/// streams its inner activity (text, reasoning, tool calls) to the main turn's
/// merged stream under the spawning call's id, and returns the subagent's final
/// report as the tool result.
///
/// The tool declares itself `Unbounded` to rig, so several spawns in one
/// assistant batch run at the same time whatever the scene's `tool_concurrency`.
pub struct SubagentTool {
    description: String,
    preamble: String,
    client: ProviderClient,
    model: String,
    tools: SubagentTools,
    activity_tx: mpsc::Sender<StreamItem>,
    activity_rx: Option<mpsc::Receiver<StreamItem>>,
    usage: Arc<std::sync::Mutex<TokenUsage>>,
    max_turns: usize,
    context_budget: Option<crate::ContextBudget>,
}

/// One turn's run settings: rig's request spec plus the run policies a turn
/// carries outside it.
///
/// The spec holds every request setting and run policy rig applies, so a caller
/// builds it once instead of threading a parameter per field through the
/// provider path. Tool concurrency is the exception: rig keeps it on the run
/// rather than in its serializable spec, so it travels here.
#[derive(Debug, Clone)]
pub struct TurnSettings {
    pub spec: riglite::agent::run::RunSpec,
    pub context_budget: Option<crate::ContextBudget>,
    pub seed_usage: Option<crate::TokenUsage>,
    /// How many tool calls of one assistant batch may run at once: the scene's
    /// `tool_concurrency`. Rig runs a batch sequentially when this is `1`.
    pub tool_concurrency: usize,
}

/// One nested-agent run: a subagent spawn, or a helper completion (a
/// compaction summarizer, a generated title, a decision check) that asks a
/// model one question with no tools.
pub struct WorkerRequest {
    pub client: ProviderClient,
    /// The tag every activity item of the run carries: the subagent's spawning
    /// call id, or the label of a helper completion. Consumers group the run's
    /// output by it.
    pub parent: String,
    pub model: String,
    pub preamble: String,
    pub task: String,
    pub tools: Vec<crate::DynamicTool>,
    pub activity_tx: mpsc::Sender<StreamItem>,
    pub usage: Arc<std::sync::Mutex<TokenUsage>>,
    pub max_turns: usize,
    pub context_budget: Option<crate::ContextBudget>,
    /// The completion this run asks for, when the caller knows it. A summarizer
    /// sets it so its request fits the window it is summarizing into; left
    /// unset, the provider's own default holds.
    pub max_tokens: Option<u64>,
}

impl SubagentTool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        description: &str,
        preamble: &str,
        client: ProviderClient,
        model: &str,
        tools: SubagentTools,
        usage: Arc<std::sync::Mutex<TokenUsage>>,
        max_turns: usize,
        context_budget: Option<crate::ContextBudget>,
    ) -> Self {
        let (activity_tx, activity_rx) = mpsc::channel(64);
        Self {
            description: description.to_string(),
            preamble: preamble.to_string(),
            client,
            model: model.to_string(),
            tools,
            activity_tx,
            activity_rx: Some(activity_rx),
            usage,
            max_turns,
            context_budget,
        }
    }

    /// The subagent's system prompt, as passed to each request.
    pub fn preamble(&self) -> &str {
        &self.preamble
    }

    pub fn take_activity_receiver(&mut self) -> Option<mpsc::Receiver<StreamItem>> {
        self.activity_rx.take()
    }

    pub fn usage_shared(&self) -> Arc<std::sync::Mutex<TokenUsage>> {
        Arc::clone(&self.usage)
    }
}

impl Clone for SubagentTool {
    fn clone(&self) -> Self {
        Self {
            description: self.description.clone(),
            preamble: self.preamble.clone(),
            client: self.client.clone(),
            model: self.model.clone(),
            tools: Arc::clone(&self.tools),
            activity_tx: self.activity_tx.clone(),
            activity_rx: None,
            usage: Arc::clone(&self.usage),
            max_turns: self.max_turns,
            context_budget: self.context_budget,
        }
    }
}

impl Tool for SubagentTool {
    const NAME: &'static str = "subagent";

    type Args = Value;
    type Output = ToolOutput;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        self.description.clone()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "A short title for the spawn (a few words, no trailing punctuation) \
                        naming what it is for: the UI shows it in place of the instruction on the \
                        subagent's row and drawer. E.g. 'Find the config loader'."
                },
                "instruction": {
                    "type": "string",
                    "description": "The complete, self-contained instruction for the subagent: what to do, \
                        the context and constraints it needs, and what to report back. The subagent cannot \
                        see this conversation and does not remember any other subagent run."
                },
                "worktree": {
                    "type": "string",
                    "enum": ["share", "fork"],
                    "description": "Where the subagent works. 'share' (default) runs it in your workspace, so \
                        its edits land directly. 'fork' isolates it in its own git worktree forked from your \
                        current state; when it finishes, its changes are applied back to your workspace \
                        automatically (and kept in the worktree on conflict). Use 'fork' when the subagent \
                        will edit files and should not race your own edits or other parallel subagents."
                }
            },
            "required": ["instruction", "title"]
        })
    }

    /// A subagent spawn hands its work to another agent and touches nothing
    /// itself: it never waits for — or holds — a slot of its batch's
    /// `tool_concurrency`, so several spawns in one reply run at the same time.
    fn scheduling(&self) -> riglite::tool::Scheduling {
        riglite::tool::Scheduling::Unbounded
    }

    async fn call(
        &self,
        ctx: &mut ToolContext,
        args: Value,
    ) -> Result<ToolOutput, ToolExecutionError> {
        let instruction = args
            .get("instruction")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if instruction.is_empty() {
            return Err(ToolExecutionError::invalid_args(
                "subagent missing string argument 'instruction'",
            ));
        }
        let worktree = match args.get("worktree").and_then(Value::as_str) {
            None => WorktreeMode::Share,
            Some(value) => WorktreeMode::parse(value).ok_or_else(|| {
                ToolExecutionError::invalid_args(format!(
                    "invalid worktree mode '{value}' (expected 'share' or 'fork')"
                ))
            })?,
        };
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // The spawn's identity is the id of the call that spawned it: rig puts
        // it in the tool's inbound context, and every inner activity item of
        // the run carries it so consumers group them onto the right spawn.
        let parent = ctx
            .get::<riglite::message::CallId>()
            .ok()
            .flatten()
            .map(|id| id.to_string())
            .unwrap_or_else(local_spawn_id);
        let prepared = (self.tools)(SpawnRequest {
            parent: parent.clone(),
            title,
            worktree,
        })
        .await
        .map_err(ToolExecutionError::other)?;
        let PreparedSpawn {
            tools,
            preamble_suffix,
            finish,
        } = prepared;
        let preamble = match preamble_suffix {
            Some(suffix) if !suffix.trim().is_empty() => {
                format!("{}\n\n{}", self.preamble, suffix.trim())
            }
            _ => self.preamble.clone(),
        };
        let request = WorkerRequest {
            client: self.client.clone(),
            parent: parent.clone(),
            model: self.model.clone(),
            preamble,
            task: instruction,
            tools,
            activity_tx: self.activity_tx.clone(),
            usage: Arc::clone(&self.usage),
            max_turns: self.max_turns,
            context_budget: self.context_budget,
            max_tokens: None,
        };
        let outcome = self.client.run_worker(&request).await;
        let ok = outcome.is_ok();
        let note = match finish {
            Some(finish) => finish(ok).await,
            None => String::new(),
        };
        match outcome {
            Ok(report) => Ok(ToolOutput::text(append_note(report, note))),
            Err(error) => Err(ToolExecutionError::other(append_note(error, note))),
        }
    }
}

/// Appends a non-empty finalizer note to a report or error text.
fn append_note(text: String, note: String) -> String {
    let note = note.trim();
    if note.is_empty() {
        text
    } else if text.trim().is_empty() {
        note.to_string()
    } else {
        format!("{text}\n\n{note}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A provider whose catalogue has no completion model (Voyageai is
    /// embeddings-only): `run_worker` refuses before any request goes out, so
    /// the tool's argument handling, call-id tagging and roster factory can be
    /// exercised without a network.
    fn refuse_client() -> ProviderClient {
        let kind = crate::ProviderKind::new(selune::ProviderType::Voyageai, None);
        ProviderClient::build(kind, Some("test-key"), None).expect("client builds")
    }

    fn tool_with(factory: SubagentTools) -> (SubagentTool, mpsc::Receiver<StreamItem>) {
        let usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
        let mut tool = SubagentTool::new(
            "spawns a subagent",
            "you are a subagent",
            refuse_client(),
            "some-model",
            factory,
            usage,
            4,
            None,
        );
        let rx = tool.take_activity_receiver().expect("activity receiver");
        (tool, rx)
    }

    /// A factory that records each spawn request and hands back an empty
    /// roster, for the argument-handling tests.
    fn recording_factory(seen: Arc<Mutex<Vec<SpawnRequest>>>) -> SubagentTools {
        Arc::new(move |request: SpawnRequest| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                seen.lock().unwrap().push(request);
                Ok(PreparedSpawn {
                    tools: Vec::new(),
                    preamble_suffix: None,
                    finish: None,
                })
            })
        })
    }

    /// The spawn's identity is the id of the call rig dispatched it under: the
    /// tool reads it from its inbound context and hands it to the roster
    /// factory, so every tool of that spawn tags its streamed output with it.
    #[tokio::test]
    async fn call_reads_its_call_id_and_builds_that_spawns_roster() {
        let seen: Arc<Mutex<Vec<SpawnRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let (tool, _rx) = tool_with(recording_factory(Arc::clone(&seen)));

        let mut ctx = ToolContext::new();
        ctx.insert(riglite::message::CallId::from_wire("call-42"))
            .expect("call id fits the context");
        // The provider refuses the run (embeddings-only), but the factory has
        // already been asked for the spawn's roster.
        let err = tool
            .call(&mut ctx, json!({ "instruction": "look around" }))
            .await
            .expect_err("no completion model on this provider");
        assert!(err.to_string().contains("embeddings"), "{err}");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].parent, "call-42");
            assert_eq!(seen[0].worktree, WorktreeMode::Share);
        }

        // Outside rig's dispatch (no call id in context) a local id stands in,
        // so the roster factory still gets a stable tag.
        let err = tool
            .call(
                &mut ToolContext::new(),
                json!({ "instruction": "look around" }),
            )
            .await
            .expect_err("no completion model on this provider");
        assert!(err.to_string().contains("embeddings"), "{err}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(
            seen[1].parent.starts_with("subagent-"),
            "fallback tag: {}",
            seen[1].parent
        );
    }

    /// A `worktree` argument switches the spawn mode, and an unknown value is
    /// refused before the roster is built.
    #[tokio::test]
    async fn call_parses_the_worktree_mode() {
        let seen: Arc<Mutex<Vec<SpawnRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let (tool, _rx) = tool_with(recording_factory(Arc::clone(&seen)));
        let err = tool
            .call(
                &mut ToolContext::new(),
                json!({ "instruction": "look around", "title": "t", "worktree": "fork" }),
            )
            .await
            .expect_err("no completion model on this provider");
        assert!(err.to_string().contains("embeddings"), "{err}");
        assert_eq!(seen.lock().unwrap()[0].worktree, WorktreeMode::Fork);
        assert_eq!(seen.lock().unwrap()[0].title, "t");

        let err = tool
            .call(
                &mut ToolContext::new(),
                json!({ "instruction": "look around", "worktree": "bogus" }),
            )
            .await
            .expect_err("invalid worktree mode must fail");
        assert!(err.to_string().contains("invalid worktree mode"), "{err}");
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "no roster for a refused call"
        );
    }

    /// The whole interface is a required `instruction`; an empty one is
    /// refused before any roster or request is built. `title` is declared
    /// required to the model but stays optional at runtime.
    #[tokio::test]
    async fn call_requires_an_instruction() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&called);
        let (tool, _rx) = tool_with(Arc::new(move |_request: SpawnRequest| {
            let flag = Arc::clone(&flag);
            Box::pin(async move {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(PreparedSpawn {
                    tools: Vec::new(),
                    preamble_suffix: None,
                    finish: None,
                })
            })
        }));
        for args in [json!({}), json!({ "instruction": "" })] {
            let err = tool
                .call(&mut ToolContext::new(), args)
                .await
                .expect_err("missing instruction must fail");
            assert!(err.to_string().contains("instruction"), "{err}");
        }
        assert!(
            !called.load(std::sync::atomic::Ordering::SeqCst),
            "no roster is built for a refused call"
        );
        let params = tool.parameters();
        assert_eq!(params["required"], json!(["instruction", "title"]));
        // A missing title is not a refusal: the spawn still runs, and the UI
        // falls back to the instruction's first line for its row.
        let err = tool
            .call(
                &mut ToolContext::new(),
                json!({ "instruction": "look around" }),
            )
            .await
            .expect_err("no completion model on this provider");
        assert!(err.to_string().contains("embeddings"), "{err}");
    }

    /// Wrapped as a dynamic tool (the way the main run registers it) the
    /// subagent keeps its unbounded scheduling and its name.
    #[test]
    fn wrapped_tool_keeps_the_subagent_name_and_unbounded_scheduling() {
        let (tool, _rx) = tool_with(Arc::new(|_request: SpawnRequest| {
            Box::pin(async {
                Ok(PreparedSpawn {
                    tools: Vec::new(),
                    preamble_suffix: None,
                    finish: None,
                })
            })
        }));
        let dynamic = crate::tool::into_dynamic(SUBAGENT_TOOL_NAME, tool);
        assert_eq!(dynamic.name().as_str(), "subagent");
        assert_eq!(dynamic.scheduling(), crate::tool::Scheduling::Unbounded);
    }
}
