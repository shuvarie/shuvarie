use crate::TokenUsage;
use futures_core::Stream;
use serde_json::Value;
use std::pin::Pin;

use crate::file_change::{FileChange, ShellStreams};

#[derive(Debug, Clone, PartialEq)]
pub enum StreamItem {
    /// A text fragment. `parent` is the subagent spawn the fragment came from
    /// (`None` for the main agent's own reply).
    Delta {
        text: String,
        parent: Option<String>,
    },
    /// A reasoning fragment; `parent` as in [`StreamItem::Delta`].
    Reasoning {
        text: String,
        parent: Option<String>,
    },
    ToolStart {
        name: String,
        args: Value,
        /// The subagent spawn the call happened inside: a subagent's inner tool
        /// calls carry the id of the main agent's spawning call; `None` marks
        /// the main agent's own calls (a `subagent` call included).
        parent: Option<String>,
        /// The provider call id (`internal_call_id`) that ties the result back
        /// to its own start when a model batches several calls of one tool.
        call_id: String,
    },
    ToolResult {
        name: String,
        output: String,
        ok: bool,
        /// The subagent spawn the call happened inside (`None` for the main
        /// agent's own calls; the `subagent` spawn's own result carries
        /// `parent: None` and `name: "subagent"`).
        parent: Option<String>,
        file_change: Option<FileChange>,
        streams: Option<ShellStreams>,
        call_id: String,
    },
    /// The main agent called the `subagent` tool: a spawn opened. `instruction`
    /// is what the main agent asked for, `title` the short label it gave the
    /// spawn for the UI (empty when the model left it out); `call_id` is the
    /// spawn's identity (every inner activity item of the run carries it as
    /// `parent`).
    SubagentStart {
        title: String,
        instruction: String,
        call_id: String,
    },
    /// A live `run_shell` output chunk, merged into the turn stream from the
    /// shared shell-output channel. `parent` tags the owning subagent spawn
    /// (`None` for the main agent — and for a chunk no single spawn owns);
    /// `call_id` is the provider call id the producing call carried in its
    /// context (`None` for a call outside rig's dispatch, which no block owns),
    /// so concurrent shells each stream onto their own call's block.
    ShellOutput {
        parent: Option<String>,
        call_id: Option<String>,
        stdout: String,
        stderr: String,
    },
    /// A file change a tool made, merged into the turn stream the moment the
    /// write landed — before the call returns. The edit tools may still wait
    /// (bounded) for the language server's diagnostics after writing; this
    /// lets the UI show the diff right away instead of holding it behind that
    /// wait. `tool` names the tool and `call_id` its provider call, so the
    /// block it belongs to can be found while the call is still running.
    ToolFileChange {
        tool: String,
        /// The subagent spawn the call happened inside (`None` for the main
        /// agent's own calls).
        parent: Option<String>,
        call_id: String,
        file_change: FileChange,
    },
    /// A still-running tool is blocked waiting on something external — e.g.
    /// the language server publishing diagnostics for a file it just wrote.
    /// `waiting_for` names it (the UI renders `Waiting for <waiting_for>…`);
    /// the call's result or finish clears it.
    ToolWaiting {
        tool: String,
        /// The subagent spawn the call happened inside (`None` for the main
        /// agent's own calls).
        parent: Option<String>,
        call_id: String,
        waiting_for: String,
    },
    /// Usage for one completed provider request within the run. Emitted once
    /// per agent iteration (main stream and subagents), so consumers can track
    /// token consumption before the run finishes. `parent` is `None` for the
    /// main stream's requests — the only ones whose context is the
    /// conversation itself — so consumers can keep the session's compaction
    /// anchor and persisted request payload on them alone; the context
    /// occupancy display anchors on every request's footprint, whichever agent
    /// ran it.
    Usage {
        usage: TokenUsage,
        parent: Option<String>,
    },
    Done {
        text: String,
        usage: TokenUsage,
    },
    /// The run was stopped because the context budget was exceeded. The
    /// caller should compact the session history before continuing.
    Overflow,
    /// The run was stopped cooperatively through its [`FlowControl`]. This is a
    /// normal end (the caller persists the partial turn as interrupted), never
    /// a retryable failure.
    ///
    /// [`FlowControl`]: crate::FlowControl
    Cancelled {
        reason: String,
    },
    /// A failure from the turn: a connection loss (timeout, reset, refused,
    /// HTTP 408/429/5xx), a provider API error, a malformed tool call, a
    /// subagent failure, ... Every turn error leads to the timeout-retry flow
    /// in core (the turn is resumed after a backoff); `reason` is a short
    /// label for the retry status row.
    Error {
        message: String,
        reason: String,
    },
}

pub type StreamStream = Pin<Box<dyn Stream<Item = StreamItem> + Send>>;
