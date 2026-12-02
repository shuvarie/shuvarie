//! The context policies this crate keeps, on top of rig's own budget hook.
//!
//! rig owns the mechanical part: [`riglite::context::ContextHook`] forecasts each
//! request, trims old tool results and old turns to fit a
//! [`Budget`](riglite::context::Budget), and stops a request nothing can trim. Two
//! policies stay here because they are this crate's, not a library's:
//!
//! - **Compaction trigger.** Shuvarie summarizes a conversation when it gets
//!   long, and only it owns those summaries. The trigger is the measured
//!   request-side cost of the last completed call crossing the usable budget,
//!   which is exact where a forecast is a guess; the run stops so the caller
//!   can compact and continue. Estimates never stop the run here.
//! - **Output cap.** One tool result larger than the cap is truncated as it
//!   lands, so it never enters the history at full size. rig's trim stubs old
//!   results past the tail, which leaves a fresh oversized one untouched.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use riglite::agent::hook::{CompletionCallEvent, OutcomeEvent};
use riglite::agent::{
    AgentHook, CompletionCallAction, HookContext, ModelTurnAction, ModelTurnFinished,
    OutcomeAction, StepEventKind,
};
use riglite::completion::Usage;
use riglite::error::ErrorKind;
use riglite::tool::ToolOutput;

/// The stop reason for the measured overflow path, kept beside the typed kind
/// so a human reading a log has a sentence.
pub const OVERFLOW_REASON: &str = "context overflow";

const CHARS_PER_TOKEN: usize = 4;

/// Estimate a text's token count with the chars/4 heuristic.
pub fn estimate_text_tokens(text: &str) -> u64 {
    text.chars().count() as u64 / CHARS_PER_TOKEN as u64
}

/// Stops the run when the conversation has outgrown the budget, and caps one
/// tool result on its way into the history.
#[derive(Debug)]
pub struct CompactionHook {
    /// What a request may read before the conversation needs compacting.
    usable: u64,
    /// The most characters of one tool result the model sees. `0` disables it.
    cap: usize,
    /// Request tokens the last completed call reported.
    last_request: Arc<AtomicU64>,
}

impl CompactionHook {
    /// A hook for a window that reads up to `usable` tokens per request, with
    /// tool results capped at `cap` characters.
    pub fn new(usable: u64, cap: usize) -> Self {
        Self {
            usable,
            cap,
            last_request: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Seed the measured trigger from the previous turn's last main request,
    /// so a resumed conversation is judged on real usage rather than a guess.
    ///
    /// A zero count is ignored, and one larger than the window is dropped: no
    /// single request reads more than the window, so a larger figure is an
    /// aggregate from an older row layout, and arming the stop against it would
    /// stop every resumption of that conversation.
    #[must_use = "the setting applies to the returned value"]
    pub fn seeded(self, usage: Usage, window: u64) -> Self {
        if let Some(tokens) = usage.request_tokens()
            && tokens > 0
            && tokens <= window
        {
            self.last_request.store(tokens, Ordering::Relaxed);
        }
        self
    }

    /// Request tokens the last completed call reported.
    pub fn last_request_tokens(&self) -> u64 {
        self.last_request.load(Ordering::Relaxed)
    }
}

impl AgentHook for CompactionHook {
    /// Only the boundaries this hook acts on. A streamed fragment would
    /// otherwise pay for a boxed hook dispatch per delta to find out it is
    /// not a boundary.
    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(
            kind,
            StepEventKind::CompletionCall
                | StepEventKind::ModelTurnFinished
                | StepEventKind::ToolDispatch
        )
    }

    async fn on_model_turn_finished(
        &self,
        _ctx: &HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        if let Some(tokens) = event.usage.request_tokens() {
            self.last_request.store(tokens, Ordering::Relaxed);
        }
        ModelTurnAction::Continue
    }

    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        _event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        if self.last_request_tokens() > self.usable {
            return CompletionCallAction::stop_with(ErrorKind::ContextOverflow, OVERFLOW_REASON);
        }
        CompletionCallAction::Continue
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        let Some(result) = event.tool_result() else {
            return OutcomeAction::Proceed;
        };
        match cap_output(result.output(), self.cap) {
            Some(text) => OutcomeAction::rewrite_tool_result(&event, text),
            None => OutcomeAction::Proceed,
        }
    }
}

/// `output` cut to `cap` characters with a note naming what was left out, or
/// `None` when the cap is off or the output fits.
///
/// A single text block — what nearly every tool reports — is measured where it
/// already lives, so an output under the cap is never rendered into a copy
/// only to be found short.
fn cap_output(output: &ToolOutput, cap: usize) -> Option<String> {
    if cap == 0 {
        return None;
    }
    if let Some(text) = output.as_text() {
        return truncate(text, cap);
    }
    truncate(&output.render(), cap)
}

/// `text` cut to `cap` characters with a note naming what was left out, or
/// `None` when the cap is off or the text fits.
fn truncate(text: &str, cap: usize) -> Option<String> {
    if cap == 0 {
        return None;
    }
    let chars = text.chars().count();
    if chars <= cap {
        return None;
    }
    let omitted = chars - cap;
    let kept: String = text.chars().take(cap).collect();
    Some(format!(
        "{kept}\n… (tool output truncated: {omitted} chars omitted to fit the context budget)"
    ))
}

#[cfg(test)]
mod tests;

