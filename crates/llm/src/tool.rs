use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use riglite::agent::hook::{HookContext, OutcomeEvent};
use riglite::agent::{AgentHook, OutcomeAction, StepEventKind};
pub use riglite::message::CallId;
use tokio::sync::mpsc::Sender;

use crate::file_change::{FileChange, ShellStreams};
use crate::stream::StreamItem;

pub use riglite::agent::tool::{DynamicTool, Tool, ToolContext, ToolSet};
pub use riglite::completion::ToolDefinition;
pub use riglite::message::ToolName;
pub use riglite::tool::{Scheduling, ToolErrorKind, ToolExecutionError, ToolOutput, ToolResult};

/// Build a rig [`ToolName`] from a roster or MCP tool name. Names reaching
/// this layer are non-empty by construction and rig's dynamic-tool
/// constructors have no error path, so an empty name is a programming error.
pub fn tool_name(name: impl Into<String>) -> ToolName {
    let name = name.into();
    debug_assert!(!name.is_empty(), "tool name must not be empty");
    ToolName::new(name).expect("tool name must not be empty")
}

/// Wrap a typed [`Tool`] as a [`DynamicTool`]. The tool reports host-only
/// [`FileChange`]s via [`ToolContext::insert_result`]; a [`FileChangeHook`]
/// attached to the run captures them and forwards them to the stream,
/// correlated by the tool call's `internal_call_id`.
pub fn into_dynamic<T>(name: impl Into<String>, tool: T) -> DynamicTool
where
    T: Tool<Args = serde_json::Value, Output = ToolOutput, Error = ToolExecutionError> + 'static,
{
    // The scheduling hint travels with the wrapper: rig reads it off the
    // dynamic tool to decide whether the call waits for a batch slot.
    let scheduling = tool.scheduling();
    let tool = Arc::new(tool);
    DynamicTool::new_with_context(
        tool_name(name),
        tool.description(),
        tool.parameters(),
        move |ctx, args| {
            let tool = Arc::clone(&tool);
            Box::pin(async move { tool.call(ctx, args).await })
        },
    )
    .with_scheduling(scheduling)
}

/// Captures host-only result metadata that tools attach to their
/// [`ToolContext`] — [`FileChange`]s from the file tools and
/// [`ShellStreams`] from `run_shell` — keyed by the tool call's
/// `internal_call_id` so the stream can correlate them with the
/// corresponding `ToolResult`. The structured failure disposition of the
/// raw result is captured alongside so `ok` does not depend on sniffing
/// the result text.
///
/// When wired with an early-finish channel, the hook additionally surfaces
/// each tool result the moment its call completes — rig only surfaces the
/// buffered `ToolResult` stream items once the whole batch settles, which
/// would otherwise leave every block of the batch spinning behind the
/// slowest call. The surfaced calls are recorded so the stream can drop
/// the later buffered duplicates.
#[derive(Clone, Default)]
pub struct FileChangeHook {
    inner: Arc<Mutex<HookState>>,
}

#[derive(Default)]
struct HookState {
    changes: HashMap<CallId, CapturedResult>,
    surfaced: HashSet<CallId>,
    finish: Option<EarlyFinish>,
}

#[derive(Clone)]
struct EarlyFinish {
    /// The subagent spawn this run belongs to (`None` for the main agent's
    /// own hook): every early-surfaced result is tagged with it.
    parent: Option<String>,
    tx: Sender<StreamItem>,
}

#[derive(Debug, Default)]
pub struct CapturedResult {
    pub file_change: Option<FileChange>,
    pub shell: Option<ShellStreams>,
    pub failed: bool,
}

impl FileChangeHook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take the result metadata recorded for a tool call, if any.
    pub fn take(&self, internal_call_id: &CallId) -> CapturedResult {
        self.inner
            .lock()
            .unwrap()
            .changes
            .remove(internal_call_id)
            .unwrap_or_default()
    }

    /// Surface each tool result to `tx` the moment its call completes,
    /// instead of waiting for rig's per-batch buffering to flush the
    /// surfaced `ToolResult` items after the whole batch settles. The send
    /// is awaited so items appended through the same channel (the subagent
    /// activity channel) keep their relative order.
    ///
    /// `parent` is the subagent spawn a nested run belongs to — every
    /// early-surfaced result of that run carries it; `None` for the main
    /// agent's own batch.
    pub fn with_early_finish(self, parent: Option<String>, tx: Sender<StreamItem>) -> Self {
        self.inner.lock().unwrap().finish = Some(EarlyFinish { parent, tx });
        self
    }

    /// Whether a call already surfaced through the early-finish channel.
    pub fn surfaced_early(&self, internal_call_id: &CallId) -> bool {
        self.inner
            .lock()
            .unwrap()
            .surfaced
            .contains(internal_call_id)
    }
}

/// Build the stream item surfaced at hook time — the same output text and
/// `ok` verdict the buffered `ToolResult` mapping derives later, so early
/// and late surfacing agree byte for byte.
fn early_stream_item(
    finish: &EarlyFinish,
    tool_name: &str,
    call_id: &CallId,
    result: &ToolResult,
    captured: &CapturedResult,
) -> StreamItem {
    let mut output = String::new();
    for content in result.output().as_content() {
        if let Some(text) = content.as_text() {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(text);
        }
    }
    let mut ok = !captured.failed;
    if output.is_empty() {
        ok = false;
        output = String::from("(no output)");
    }
    StreamItem::ToolResult {
        name: tool_name.to_string(),
        output,
        ok,
        parent: finish.parent.clone(),
        file_change: captured.file_change.clone(),
        streams: captured.shell.clone(),
        call_id: call_id.to_string(),
    }
}

impl AgentHook for FileChangeHook {
    /// Tool results only: this hook captures metadata at the tool boundary and
    /// has nothing to say about model-turn events.
    fn observes(&self, kind: StepEventKind) -> bool {
        kind == StepEventKind::ToolDispatch
    }

    fn on_outcome(
        &self,
        _ctx: &HookContext,
        event: OutcomeEvent<'_>,
    ) -> impl futures_util::Future<Output = OutcomeAction> + Send {
        let (tx, item) = match (event.tool_result(), event.call_id, event.tool_name()) {
            (Some(result), Some(call_id), Some(tool_name)) => {
                let context = event.tool_context();
                let mut captured = CapturedResult {
                    failed: result.is_error(),
                    ..CapturedResult::default()
                };
                if let Some(change) =
                    context.and_then(|context| context.result::<FileChange>().ok().flatten())
                {
                    captured.file_change = Some(change);
                }
                if let Some(shell) =
                    context.and_then(|context| context.result::<ShellStreams>().ok().flatten())
                {
                    captured.shell = Some(shell);
                }
                let mut inner = self.inner.lock().unwrap();
                match inner.finish.clone() {
                    Some(finish) => {
                        let item =
                            early_stream_item(&finish, tool_name, call_id, result, &captured);
                        inner.surfaced.insert(call_id.clone());
                        (Some(finish.tx), Some(item))
                    }
                    None => {
                        if captured.file_change.is_some()
                            || captured.shell.is_some()
                            || captured.failed
                        {
                            inner.changes.insert(call_id.clone(), captured);
                        }
                        (None, None)
                    }
                }
            }
            _ => (None, None),
        };
        async move {
            if let (Some(tx), Some(item)) = (tx, item) {
                let _ = tx.send(item).await;
            }
            OutcomeAction::Proceed
        }
    }
}
