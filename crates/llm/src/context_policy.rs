//! The context policies this crate keeps, on top of rig's own budget hook.
//!
//! rig owns the mechanical part: [`riglite::context::ContextHook`] forecasts each
//! request, trims old tool results and old turns to fit a
//! [`Budget`](riglite::context::Budget), and stops a request nothing can trim. Two
//! policies stay here because they are this crate's, not a library's:
//!
//! - **Compaction trigger.** Shuvarie summarizes a conversation when it gets
//!   long, and only it owns those summaries. The trigger is the measured
//!   request-side cost of the last completed call leaving less than the
//!   model's reserve free, which is exact where a forecast is a guess; the run
//!   stops so the caller can compact and continue. Estimates never stop the run
//!   here.
//! - **Output cap.** One tool result larger than the cap is truncated as it
//!   lands, so it never enters the history at full size. rig's trim stubs old
//!   results past the tail, which leaves a fresh oversized one untouched.
//!
//! The reserve a stop is measured against follows the model's window
//! ([`reserve`](crate::reserve)) rather than a constant: a provider rejects a
//! request whose prompt plus `max_tokens` exceeds the window, so a pending
//! completion that does not fit has to be paid for before the cliff edge rather
//! than at it. A configured reserve replaces the derived one.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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

/// Stops the run when the conversation has outgrown its window's reserve, and
/// caps one tool result on its way into the history.
#[derive(Debug)]
pub struct CompactionHook {
    /// The model's request window in tokens. `0` disables the trigger: an
    /// unknown window must not summarize a model out from under the user on
    /// its first turn.
    window: u64,
    /// An explicit reserve that replaces the window-derived one. `0` derives it.
    reserved: u64,
    /// The completion the next request will ask for, once a caller knows it.
    /// `0` derives the reserve from the window alone.
    max_output_tokens: u64,
    /// The most characters of one tool result the model sees. `0` disables it.
    cap: usize,
    /// Request tokens the last completed call reported.
    last_request: Arc<AtomicU64>,
}

impl CompactionHook {
    /// A hook for a model whose request window is `window` tokens, keeping
    /// `reserved` free (0 derives it from the window), with tool results capped
    /// at `cap` characters.
    pub fn new(window: u64, reserved: u64, cap: usize) -> Self {
        Self {
            window,
            reserved,
            max_output_tokens: 0,
            cap,
            last_request: Arc::new(AtomicU64::new(0)),
        }
    }

    /// This hook measuring the stop against a pending completion of `tokens`,
    /// so a generous `max_tokens` moves the cliff edge closer instead of
    /// walking over it. Ignored when an explicit reserve was given.
    #[must_use = "the setting applies to the returned value"]
    pub fn with_max_output_tokens(mut self, tokens: u64) -> Self {
        self.max_output_tokens = tokens;
        self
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

    /// The tokens the trigger keeps free: the configured reserve, else the one
    /// the window affords.
    pub fn reserve_tokens(&self) -> u64 {
        match self.reserved {
            0 => crate::reserve(self.window, self.max_output_tokens),
            reserved => reserved,
        }
    }

    /// Whether the measured request leaves less than the reserve free, so the
    /// next round trip is at risk.
    ///
    /// An unknown window never stops. An explicit reserve is measured the way
    /// the configured one always was — `used` at or past `window - reserve` —
    /// while a derived one also accounts for the pending completion.
    pub fn should_compact(&self) -> bool {
        if self.window == 0 {
            return false;
        }
        match self.reserved {
            0 => crate::should_compact(
                self.last_request_tokens(),
                self.window,
                self.max_output_tokens,
            ),
            _ => self.window.saturating_sub(self.last_request_tokens()) <= self.reserve_tokens(),
        }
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
        if self.should_compact() {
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
