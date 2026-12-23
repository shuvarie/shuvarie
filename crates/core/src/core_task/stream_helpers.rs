use super::*;

/// Whether a stream item is the attempt getting somewhere: text or reasoning it
/// streamed, a tool call or its result, a live shell chunk, a request that
/// completed. `Overflow`/`Error` are the attempt ending instead, and an empty
/// text or reasoning item reports nothing that happened.
pub(super) fn shows_progress(item: &shuvarie_llm::StreamItem) -> bool {
    match item {
        shuvarie_llm::StreamItem::Delta { text, .. }
        | shuvarie_llm::StreamItem::Reasoning { text, .. } => !text.is_empty(),
        shuvarie_llm::StreamItem::ToolStart { .. }
        | shuvarie_llm::StreamItem::ToolResult { .. }
        | shuvarie_llm::StreamItem::ToolFileChange { .. }
        | shuvarie_llm::StreamItem::ToolWaiting { .. }
        | shuvarie_llm::StreamItem::SubagentStart { .. }
        | shuvarie_llm::StreamItem::ShellOutput { .. }
        | shuvarie_llm::StreamItem::Usage { .. }
        | shuvarie_llm::StreamItem::Done { .. } => true,
        shuvarie_llm::StreamItem::Overflow
        | shuvarie_llm::StreamItem::Cancelled { .. }
        | shuvarie_llm::StreamItem::Error { .. } => false,
    }
}

/// Announce that a queued call took a free slot and began executing, so the UI
/// can leave the block's waiting state.
pub(super) async fn announce_tool_running(event_tx: &Sender<Event>, call: QueuedCall) {
    let _ = event_tx
        .send(Event::ToolRunning {
            name: call.name,
            parent: call.parent,
            call_id: call.call_id,
        })
        .await;
}

/// The clock of a call that waited for a concurrency slot starts when its turn
/// comes, not when the batch announced it: the wait in the queue is not time the
/// call spent running, so the block's live timer (which the UI restarts on
/// [`Event::ToolRunning`]) and the duration this turn records count only the
/// run. Resets whichever record the call left at its announcement — a manager or
/// worker tool call, a worker-tool start, and the turn's kill backup.
pub(super) async fn restart_promoted_clock(
    call: &QueuedCall,
    pending_tool_args: &mut HashMap<String, PendingTool>,
    pending_subagent_tools: &mut HashMap<String, PendingTool>,
    pending_subagents: &mut HashMap<String, PendingSubagent>,
    turn_state: &Arc<Mutex<TurnState>>,
) {
    let now = std::time::Instant::now();
    for pending in [
        pending_tool_args.get_mut(&call.call_id),
        pending_subagent_tools.get_mut(&call.call_id),
    ]
    .into_iter()
    .flatten()
    {
        pending.started = now;
    }
    if let Some(pending) = pending_subagents.get_mut(&call.call_id) {
        pending.started = now;
    }
    let mut ts = turn_state.lock().await;
    if let Some(pending) = ts
        .pending_tools
        .iter_mut()
        .find(|pending| pending.call_id == call.call_id)
    {
        pending.started = now;
    }
}

/// Whether `item` opens the next turn action while `action` has just
/// completed one — the boundary at which a queued steered prompt cuts in.
/// A boundary is a completed action followed by a different action starting:
/// mid-segment deltas (thinking streaming into more thinking, text into more
/// text) continue the running action and never cut, so a steered prompt is
/// sent after each completed action rather than mid-action. The first action
/// of a turn (Fresh) cannot be preempted and a running tool batch (Tools)
/// must settle first; bookkeeping items (usage, worker activity, empty
/// deltas) never start an action.
pub(super) fn starts_action_after_boundary(
    item: &shuvarie_llm::StreamItem,
    action: &ActionPhase,
) -> bool {
    if matches!(action, ActionPhase::Fresh | ActionPhase::Tools) {
        return false;
    }
    let starting = match item {
        // Only the main agent's own items move its action: a subagent's inner
        // activity never cuts in a steered prompt.
        shuvarie_llm::StreamItem::Delta { text, parent: None } if !text.is_empty() => {
            Some(ActionPhase::Text)
        }
        shuvarie_llm::StreamItem::Reasoning { text, parent: None } if !text.is_empty() => {
            Some(ActionPhase::Thinking)
        }
        shuvarie_llm::StreamItem::ToolStart { parent: None, .. } => Some(ActionPhase::Tools),
        shuvarie_llm::StreamItem::SubagentStart { .. } => Some(ActionPhase::Tools),
        _ => None,
    };
    match (action, starting) {
        // Between actions any next main-stream action starting is the
        // boundary (the settle check below dispatches on completion alone).
        (ActionPhase::Between, Some(_)) => true,
        // Mid-segment deltas continue the running action; only an item
        // starting a different action means the running one completed.
        (ActionPhase::Thinking, Some(started)) => started != ActionPhase::Thinking,
        (ActionPhase::Text, Some(started)) => started != ActionPhase::Text,
        _ => false,
    }
}

/// Append a text run to a subagent spawn's inner chat: consecutive deltas
/// extend the trailing text item.
pub(super) fn push_subagent_text(items: &mut Vec<SubagentItem>, text: &str) {
    match items.last_mut() {
        Some(SubagentItem::Text { text: existing }) => existing.push_str(text),
        _ => items.push(SubagentItem::Text {
            text: text.to_string(),
        }),
    }
}

/// Append a reasoning run to a subagent spawn's inner chat: consecutive deltas
/// extend the trailing reasoning item, whose duration follows `started`.
pub(super) fn push_subagent_reasoning(
    items: &mut Vec<SubagentItem>,
    text: &str,
    started: &mut HashMap<String, std::time::Instant>,
    parent: &str,
) {
    if let Some(SubagentItem::Reasoning {
        text: existing,
        duration_ms,
    }) = items.last_mut()
    {
        existing.push_str(text);
        if let Some(at) = started.get(parent) {
            *duration_ms = at.elapsed().as_millis() as u64;
        }
        return;
    }
    let at = *started
        .entry(parent.to_string())
        .or_insert_with(std::time::Instant::now);
    items.push(SubagentItem::Reasoning {
        text: text.to_string(),
        duration_ms: at.elapsed().as_millis() as u64,
    });
}

/// Resolve a streamed shell chunk to the still-running `run_shell` call it
/// belongs to. Candidates are the pending calls of the chunk's agent (the main
/// map for `parent: None`, the subagent-spawn map otherwise) whose name and
/// serialized command match the chunk; a single match identifies the call, an
/// ambiguous or already-settled call stays unresolved.
pub(super) fn resolve_shell_call(
    parent: &Option<String>,
    command: &str,
    pending_tool_args: &std::collections::HashMap<String, PendingTool>,
    pending_subagent_tools: &std::collections::HashMap<String, PendingTool>,
) -> Option<String> {
    let matched: Vec<&String> = match parent {
        None => pending_tool_args
            .iter()
            .filter(|(_, pending)| {
                pending.name == "run_shell"
                    && args_command(&pending.args_json).as_deref() == Some(command)
            })
            .map(|(id, _)| id)
            .collect(),
        Some(_) => pending_subagent_tools
            .iter()
            .filter(|(_, pending)| {
                &pending.parent == parent
                    && pending.name == "run_shell"
                    && args_command(&pending.args_json).as_deref() == Some(command)
            })
            .map(|(id, _)| id)
            .collect(),
    };
    match matched.as_slice() {
        [id] => Some((*id).clone()),
        _ => None,
    }
}

pub(super) fn args_command(args_json: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(args_json)
        .ok()?
        .get("command")?
        .as_str()
        .map(str::to_owned)
}

/// Merge the turn's live side channels into the turn stream: `run_shell`'s
/// output chunks become `StreamItem`s the stream loop handles like any other
/// item. `select_all` polls the LLM/worker sub-streams first, so a call's
/// `ToolStart` is always processed before its own chunks and the chunk resolves
/// to its call id.
pub(super) fn merge_turn_channels(
    stream: shuvarie_llm::StreamStream,
    shell_rx: tokio::sync::mpsc::Receiver<crate::tools::ShellChunk>,
    progress_rx: tokio::sync::mpsc::Receiver<crate::tools::ToolProgressChunk>,
) -> shuvarie_llm::StreamStream {
    let chunks = futures_util::stream::unfold(shell_rx, |mut rx| async move {
        let chunk = rx.recv().await?;
        Some((
            shuvarie_llm::StreamItem::ShellOutput {
                parent: chunk.parent,
                command: chunk.command,
                stdout: chunk.stdout,
                stderr: chunk.stderr,
            },
            rx,
        ))
    });
    // A tool's progress reports, delivered the moment they happen: the file
    // change so the TUI shows the diff while the tool may still be waiting on
    // the language server for diagnostics, and the wait itself so the block
    // can say what it is blocked on.
    let updates = futures_util::stream::unfold(progress_rx, |mut rx| async move {
        let chunk = rx.recv().await?;
        let item = match chunk.progress {
            crate::tools::ToolProgress::FileChange(file_change) => {
                shuvarie_llm::StreamItem::ToolFileChange {
                    tool: chunk.tool,
                    parent: chunk.parent,
                    call_id: chunk.call_id,
                    file_change,
                }
            }
            crate::tools::ToolProgress::Waiting(waiting_for) => {
                shuvarie_llm::StreamItem::ToolWaiting {
                    tool: chunk.tool,
                    parent: chunk.parent,
                    call_id: chunk.call_id,
                    waiting_for,
                }
            }
        };
        Some((item, rx))
    });
    Box::pin(futures_util::stream::select_all([
        stream,
        Box::pin(chunks),
        Box::pin(updates),
    ]))
}

/// Reset a promoted side-question call's timer: the wait in the concurrency
/// queue is not time the call spent running.
pub(super) fn restart_side_pending_clock(
    call: &QueuedCall,
    pending_tool_args: &mut HashMap<String, PendingTool>,
    pending_subagent_tools: &mut HashMap<String, PendingTool>,
    pending_subagents: &mut HashMap<String, PendingSubagent>,
) {
    let now = std::time::Instant::now();
    for pending in [
        pending_tool_args.get_mut(&call.call_id),
        pending_subagent_tools.get_mut(&call.call_id),
    ]
    .into_iter()
    .flatten()
    {
        pending.started = now;
    }
    if let Some(pending) = pending_subagents.get_mut(&call.call_id) {
        pending.started = now;
    }
}
