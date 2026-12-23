use super::*;

/// A pending permission ask: the side-question fork that owns it (`None` for
/// the main turn) and the responder the core answers through.
pub(super) type PendingPermission = (Option<u64>, oneshot::Sender<PermissionAnswer>);

/// A pending GPG passphrase prompt: its side-question fork (`None` for the
/// main turn) and the responder.
pub(super) type PendingPassphrase = (Option<u64>, oneshot::Sender<Option<String>>);

/// One `/btw` side-question run: the control handle that asks the run to stop
/// at its next boundary and the task forwarding its events.
pub(super) struct SideRun {
    pub(super) flow: shuvarie_llm::FlowControl,
    pub(super) task: tokio::task::JoinHandle<()>,
}

/// How a streamed turn ended, reported back to the run loop so it can decide
/// whether to auto-continue after a context overflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StreamOutcome {
    /// The turn completed normally (or was cancelled).
    Finished,
    /// The turn was cut at an action boundary so a queued steered prompt
    /// could take over. The partial output is persisted as interrupted.
    Preempted,
    /// The turn was stopped because the context budget overflowed. `compacted`
    /// is true when the session history was successfully summarized so the
    /// next turn can continue with `[summary, tail]`.
    Overflowed { compacted: bool },
    /// The run was stopped cooperatively through its flow control (a user
    /// cancel). The partial turn is persisted as interrupted and no retry is
    /// scheduled.
    Cancelled,
    /// The turn failed with an error that schedules the timeout retry (a
    /// connection failure, provider API error, malformed tool call, worker
    /// failure, ...). The run loop resumes the turn after a backoff, up to
    /// `[retry].max-retries`; on exhaustion the error surfaces as
    /// `StreamError`. `progressed` is whether the attempt got anywhere before
    /// it died (see [`shows_progress`]): the retry budget is a chain of
    /// back-to-back failures, so an attempt that got going ends the chain its
    /// predecessors were on.
    RetryableFailure {
        reason: String,
        message: String,
        progressed: bool,
    },
}

/// How a resumed turn picks up after an interrupted attempt.
///
/// The mode decides what the *pane* shows, never what the model is asked or
/// which reply row the answer lands in: [`ResumePlan::of`] derives the request
/// for both. A retry keeps the pane's in-flight turn (the attempt was never
/// committed as interrupted), so the resumed output appends to it; an overflow
/// changed the history under the turn, so the pane reloads the compacted
/// session first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResumeMode {
    /// A turn retry after a connection/provider failure: the resumed attempt
    /// continues the interrupted reply row in place ([`Continuation`]) and the
    /// pane keeps its in-flight turn, so the retry looks like the cut attempt
    /// never stopped.
    TurnRetry,
    /// An auto-continue after a context overflow: compaction changed the
    /// history under the turn, so the pane reloads the compacted session and
    /// the resumed attempt still fills the interrupted reply row.
    Overflow,
}

/// A scheduled turn retry: when it fires plus the original error
/// message (re-emitted as `StreamError` if the user cancels the wait).
pub(super) struct PendingRetry {
    pub(super) deadline: tokio::time::Instant,
    pub(super) message: String,
}

/// Escalating retry delay schedule: 3s, 5s, 10s, 20s, 30s, then 60s for
/// every further attempt.
pub(super) struct RetrySchedule;

impl RetrySchedule {
    const DELAYS_SECS: [u64; 5] = [3, 5, 10, 20, 30];
    const MAX_DELAY_SECS: u64 = 60;

    pub(super) fn delay_secs(attempt: usize) -> u64 {
        Self::DELAYS_SECS
            .get(attempt.saturating_sub(1))
            .copied()
            .unwrap_or(Self::MAX_DELAY_SECS)
    }
}

/// Which turn action the main stream is currently in, tracked so a steered
/// prompt can cut in when the running action completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActionPhase {
    /// Nothing streamed yet this turn: the first action cannot be preempted.
    Fresh,
    /// A reasoning segment is streaming.
    Thinking,
    /// Text deltas are streaming.
    Text,
    /// A tool batch is running (some calls started, results pending).
    Tools,
    /// The last action completed — the whole tool batch settled and surfaced
    /// its results. The next main-stream item starting any action is the
    /// boundary at which a queued steered prompt dispatches.
    Between,
}

/// Whether the agent loop is occupied: a live stream or a scheduled
/// turn retry. Steered prompts queue while this is true.
pub(super) fn is_busy(ctx: &CoreCtx, pending_retry: Option<&PendingRetry>) -> bool {
    ctx.active_stream.as_ref().is_some_and(|h| !h.is_finished()) || pending_retry.is_some()
}

/// Decide the next turn-retry step: `None` when retrying is disabled
/// (`max_retries == 0`) or the cap is reached (give up), otherwise the
/// 1-based attempt number and its delay.
pub(super) fn next_turn_retry(attempts_so_far: usize, max_retries: usize) -> Option<(usize, u64)> {
    let attempt = attempts_so_far.checked_add(1)?;
    if attempt > max_retries {
        return None;
    }
    Some((attempt, RetrySchedule::delay_secs(attempt)))
}

/// Which session (if any) to load when the core task starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartupSession {
    #[default]
    None,
    /// Resume the most recently updated session (`-c` / `--current`).
    MostRecent,
    /// Resume the session with the given UUID (`-s` / `--session`).
    Session(uuid::Uuid),
}

#[derive(Debug, Default)]
pub(super) struct TurnState {
    pub(super) assistant_message_id: Option<u64>,
    pub(super) assistant_seq: u64,
    /// The dense index of the reply row this attempt continues (a turn retry),
    /// `None` for a fresh attempt: the resumed attempt fills that row in place
    /// instead of pushing a second partial reply under it.
    pub(super) continuing_seq: Option<u64>,
    /// Which model (and scene) this turn streams under; persisted with the
    /// assistant row and recorded in the session's per-model usage list.
    pub(super) attribution: shuvarie_db::Attribution,
    pub(super) text_segments: Vec<shuvarie_db::TextSegment>,
    pub(super) pending_reasoning: Vec<shuvarie_db::ReasoningSegment>,
    pub(super) tool_records: Vec<crate::tool_record::ToolRecord>,
    /// Tool calls started but not yet finished, in start order: when the turn
    /// is cut they persist as killed records so a reload keeps their blocks.
    pub(super) pending_tools: Vec<PendingToolCall>,
    /// Each subagent spawn's inner chat accumulated so far, keyed by the spawn's
    /// call id: a turn cut mid-spawn persists the partial transcript with the
    /// killed record.
    pub(super) subagent_transcripts: HashMap<String, Vec<crate::tool_record::SubagentItem>>,
    /// When the turn's wall clock started — the prompt being accepted. Kept
    /// across a retry's resume ([`CoreCtx::resume_last_turn`] re-sends on the
    /// same start) so the committed reply row records the whole turn: failed
    /// attempts, compaction pauses, and tool calls all inside it. `None` when
    /// the caller had no start to hand over (tests).
    pub(super) started: Option<std::time::Instant>,
    /// Set once this attempt has entered a terminal sequence — the reply
    /// commit, the error/overflow persist, or compaction. The run loop must not
    /// abort the task now: [`cut_running_stream`] leaves it to finish and
    /// report its own outcome, exactly as it already does while a steer cut is
    /// finalizing. Without this, a cancel racing the commit or a compaction
    /// splice tears the row (or detaches the tail from the active path).
    pub(super) finishing: bool,
}

impl TurnState {
    /// How long the turn has been running, or `None` when its clock is
    /// unknown.
    pub(super) fn elapsed_ms(&self) -> Option<u64> {
        self.started
            .map(|started| started.elapsed().as_millis() as u64)
    }

    /// The turn's display metadata for its reply row: which model and scene it
    /// ran under, and how long it took.
    pub(super) fn meta(&self) -> crate::MessageMeta {
        crate::MessageMeta {
            model_code: self.attribution.model_code.clone(),
            scene: self.attribution.scene.clone(),
            duration_ms: self.elapsed_ms(),
        }
    }
}

/// A tool call whose result has not arrived yet: the serialized args plus the
/// moment the call started, so the finished call can record its duration. The
/// name and owning worker also let a streamed shell chunk resolve back to its
/// own call.
pub(super) struct PendingTool {
    pub(super) name: String,
    /// The subagent spawn the call belongs to (`None` for the main agent).
    pub(super) parent: Option<String>,
    pub(super) args_json: String,
    pub(super) started: std::time::Instant,
}

/// A started tool call tracked in [`TurnState`] so an interrupted turn can
/// persist the calls that never returned as killed records.
#[derive(Debug, Clone)]
pub(super) struct PendingToolCall {
    pub(super) call_id: String,
    pub(super) name: String,
    pub(super) args_json: String,
    pub(super) started: std::time::Instant,
}

/// One subagent spawn in flight: the `subagent` call's serialized args (the
/// instruction) and when it started, so its record carries both.
pub(super) struct PendingSubagent {
    pub(super) args_json: String,
    pub(super) started: std::time::Instant,
}

/// Which rig tool batch a call belongs to (see [`ToolGate`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum ToolBatch {
    /// A call of the manager stream's own batch: the host tools and the
    /// `subagent` spawn alike — a spawn is a dynamic tool of that same batch,
    /// so it spends from the same concurrency budget.
    Manager,
    /// A call inside one subagent spawn's own run, keyed by the id of the call
    /// that spawned it (`run_worker_agent` tags every inner call with it).
    Subagent(String),
}

/// A call the model emitted for a batch: what the UI needs to find the block
/// again once the call's turn to run comes.
#[derive(Debug)]
pub(super) struct QueuedCall {
    pub(super) call_id: String,
    pub(super) name: String,
    /// The subagent spawn the call belongs to (`None` for the main agent's own
    /// calls, a `subagent` spawn included).
    pub(super) parent: Option<String>,
}

#[derive(Default)]
pub(super) struct BatchQueue {
    /// Started calls whose result has not arrived yet, in start order.
    pub(super) running: Vec<String>,
    /// Calls emitted for the batch that have not started: they wait for a slot,
    /// in call order — the order rig polls them in.
    pub(super) queued: std::collections::VecDeque<QueuedCall>,
}

/// Splits a batched tool call into running or waiting.
///
/// rig emits every call of an assistant message's tool batch up front, before
/// any of them executes, and then starts them in call order at most
/// `tool_concurrency` at a time. A call past the free slots has therefore not
/// begun: it waits for an earlier call to settle. Tracking that split lets the
/// UI show a queued call as waiting instead of spinning every block of the
/// batch until its slowest call returns.
pub(super) struct ToolGate {
    /// Slots per batch: the scene's `tool_concurrency` for the manager stream,
    /// and rig's sequential default inside a worker run (shuvarie never sets a
    /// worker run's concurrency).
    pub(super) concurrency: usize,
    pub(super) batches: std::collections::HashMap<ToolBatch, BatchQueue>,
}

impl ToolGate {
    pub(super) fn new(concurrency: usize) -> Self {
        Self {
            concurrency: concurrency.max(1),
            batches: std::collections::HashMap::new(),
        }
    }

    /// The slots one batch has: the scene's `tool_concurrency` for the manager
    /// stream, and rig's sequential default inside a subagent's own run
    /// (shuvarie never sets a subagent run's concurrency).
    pub(super) fn slots(&self, batch: &ToolBatch) -> usize {
        match batch {
            ToolBatch::Manager => self.concurrency,
            ToolBatch::Subagent(_) => 1,
        }
    }

    /// Record a call the model emitted for `batch`. `true` when the call takes
    /// one of the batch's slots and runs now; `false` when the batch's earlier
    /// calls hold them all and it queues behind them.
    pub(super) fn start(&mut self, batch: ToolBatch, call: QueuedCall) -> bool {
        let slots = self.slots(&batch);
        let queue = self.batches.entry(batch).or_default();
        if queue.running.len() < slots {
            queue.running.push(call.call_id);
            true
        } else {
            queue.queued.push_back(call);
            false
        }
    }

    /// Record that the call `call_id` of `batch` settled, freeing its slot: the
    /// call that takes the slot, if one waited for it. rig starts a batch's
    /// calls in call order, so that is the queue's front.
    pub(super) fn settle(&mut self, batch: ToolBatch, call_id: &str) -> Option<QueuedCall> {
        let slots = self.slots(&batch);
        let queue = self.batches.get_mut(&batch)?;
        match queue.running.iter().position(|running| running == call_id) {
            Some(index) => {
                queue.running.remove(index);
            }
            // A call that never ran — a sibling failed the batch fast, or a hook
            // skipped it — holds no slot: drop it from the queue instead.
            None => queue.queued.retain(|queued| queued.call_id != call_id),
        }
        let promoted = if queue.running.len() < slots {
            queue.queued.pop_front()
        } else {
            None
        };
        if let Some(call) = &promoted {
            queue.running.push(call.call_id.clone());
        }
        // The batch is over once the last of its calls settled: the next batch
        // under this key starts from empty slots.
        if queue.running.is_empty() && queue.queued.is_empty() {
            self.batches.remove(&batch);
        }
        promoted
    }
}
