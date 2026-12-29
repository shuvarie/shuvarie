//! The context policies this crate keeps, on top of rig's own budget hook.
//!
//! rig owns the mechanical part: [`riglite::context::ContextHook`] forecasts each
//! request, trims old tool results and old turns to fit a
//! [`Budget`](riglite::context::Budget), and stops a request nothing can trim. Three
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
//! - **Pruning old tool output.** [`tool_outputs`] replaces the body of stale
//!   results in a request's history with a one-line skeleton that names what
//!   ran and how much went, keeping the call in place so the model still knows
//!   what it already tried. This is a view decision only: the stored session
//!   keeps every output and the UI still shows it.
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
use riglite::context::Budget;
use riglite::error::ErrorKind;
use riglite::memory::ClearToolOutputs;
use riglite::message::{Message, Text, ToolResultContent};
use riglite::tool::ToolOutput;

/// The stop reason for the measured overflow path, kept beside the typed kind
/// so a human reading a log has a sentence.
pub const OVERFLOW_REASON: &str = "context overflow";

const CHARS_PER_TOKEN: usize = 4;

/// One turn's request budget plus the window its proactive compaction trigger
/// may trust.
///
/// The request budget always needs a number: a model the catalog does not know
/// is bounded by `[context] fallback-context-length`, so rig's trimming keeps a
/// request from growing past what a provider might accept. That number is a
/// guess, though, and is not the model's window. Feeding the guess to
/// [`CompactionHook`] would stop a custom or local model for compaction after a
/// few rounds against a window it may not have. `trigger_window` therefore
/// carries the catalog's window when the catalog knows the model, and `0` —
/// disabled — when it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    inner: Budget,
    trigger_window: u64,
}

impl ContextBudget {
    /// A budget for a model whose window is `window` tokens. The trigger trusts
    /// the same window until [`Self::with_trigger_window`] says otherwise.
    pub fn new(window: u64) -> Self {
        Self {
            inner: Budget::new(window),
            trigger_window: window,
        }
    }

    /// The window the measured compaction trigger may trust: the catalog's
    /// window for the model, or `0` when the catalog does not know it.
    #[must_use = "the setting applies to the returned value"]
    pub fn with_trigger_window(mut self, window: u64) -> Self {
        self.trigger_window = window;
        self
    }

    /// See [`Budget::reserved`].
    #[must_use = "the setting applies to the returned value"]
    pub fn reserved(mut self, tokens: u64) -> Self {
        self.inner = self.inner.reserved(tokens);
        self
    }

    /// See [`Budget::tail`].
    #[must_use = "the setting applies to the returned value"]
    pub fn tail(mut self, tokens: u64) -> Self {
        self.inner = self.inner.tail(tokens);
        self
    }

    /// See [`Budget::per_result`].
    #[must_use = "the setting applies to the returned value"]
    pub fn per_result(mut self, tokens: u64) -> Self {
        self.inner = self.inner.per_result(tokens);
        self
    }

    /// See [`Budget::allow_drop`].
    #[must_use = "the setting applies to the returned value"]
    pub fn allow_drop(mut self, allow: bool) -> Self {
        self.inner = self.inner.allow_drop(allow);
        self
    }

    /// See [`Budget::prune`].
    #[must_use = "the setting applies to the returned value"]
    pub fn prune(mut self, prune: bool) -> Self {
        self.inner = self.inner.prune(prune);
        self
    }

    /// See [`Budget::preamble`].
    #[must_use = "the setting applies to the returned value"]
    pub fn preamble(mut self, tokens: u64) -> Self {
        self.inner = self.inner.preamble(tokens);
        self
    }

    /// The window the request budget is sized against.
    pub fn window(&self) -> u64 {
        self.inner.window()
    }

    /// The window the proactive compaction trigger may trust; `0` disables it.
    pub fn trigger_window(&self) -> u64 {
        self.trigger_window
    }

    /// Whether stale tool output may be pruned from the request.
    pub fn allows_prune(&self) -> bool {
        self.inner.allows_prune()
    }

    /// The tokens kept free for the answer.
    pub fn reserved_tokens(&self) -> u64 {
        self.inner.reserved_tokens()
    }

    /// The rig budget this wraps, for rig's own hooks.
    pub fn inner(&self) -> Budget {
        self.inner
    }
}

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

    /// The tokens the trigger keeps free: the configured reserve (else the one
    /// the window affords), extended to cover the completion the next request
    /// will ask for.
    ///
    /// A configured reserve is a floor, not a cap: an explicit number says how
    /// much room the user wants left, and a pending `max_tokens` larger than that
    /// still has to fit or the provider refuses the request.
    pub fn reserve_tokens(&self) -> u64 {
        let base = match self.reserved {
            0 => crate::reserve(self.window, 0),
            reserved => reserved,
        };
        base.max(crate::output_reserve(self.window, self.max_output_tokens))
    }

    /// Whether the measured request leaves less than the reserve free, so the
    /// next round trip is at risk. An unknown window never stops.
    pub fn should_compact(&self) -> bool {
        if self.window == 0 {
            return false;
        }
        self.window.saturating_sub(self.last_request_tokens()) <= self.reserve_tokens()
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
            Some(output) => OutcomeAction::rewrite_tool_output(&event, output),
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
///
/// A result carrying an image keeps the image: `render()` would serialize its
/// base64 into the character count (dropping the image for any real
/// screenshot), so a multimodal result caps only its text blocks, and the
/// image is bounded where the tool produced it instead.
fn cap_output(output: &ToolOutput, cap: usize) -> Option<ToolOutput> {
    if cap == 0 {
        return None;
    }
    if output
        .as_content()
        .iter()
        .any(|block| matches!(block, ToolResultContent::Image(_)))
    {
        return cap_text_blocks(output, cap);
    }
    if let Some(text) = output.as_text() {
        return truncate(text, cap).map(ToolOutput::text);
    }
    truncate(&output.render(), cap).map(ToolOutput::text)
}

/// The text blocks of a multimodal output cut to `cap` characters, the image
/// blocks kept as they are. `None` when the text fits.
fn cap_text_blocks(output: &ToolOutput, cap: usize) -> Option<ToolOutput> {
    let total: usize = output
        .as_content()
        .iter()
        .map(|block| match block {
            ToolResultContent::Text(text) => text.text.chars().count(),
            ToolResultContent::Json { value } => value.to_string().chars().count(),
            ToolResultContent::Image(_) => 0,
        })
        .sum();
    if total <= cap {
        return None;
    }
    let mut remaining = cap;
    let mut omitted = 0;
    let mut blocks: Vec<ToolResultContent> = Vec::with_capacity(output.as_content().len());
    for block in output.as_content() {
        match block {
            ToolResultContent::Image(_) => blocks.push(block.clone()),
            ToolResultContent::Text(text) => {
                let text = &text.text;
                let chars = text.chars().count();
                if chars <= remaining {
                    blocks.push(block.clone());
                    remaining -= chars;
                } else {
                    let kept = shuvarie_types::text::char_prefix(text, remaining);
                    omitted += chars - kept.chars().count();
                    remaining = 0;
                    if !kept.is_empty() {
                        blocks.push(ToolResultContent::Text(Text::new(kept)));
                    }
                }
            }
            ToolResultContent::Json { value } => {
                let text = value.to_string();
                let chars = text.chars().count();
                if chars <= remaining {
                    blocks.push(block.clone());
                    remaining -= chars;
                } else {
                    let kept = shuvarie_types::text::char_prefix(&text, remaining);
                    omitted += chars - kept.chars().count();
                    remaining = 0;
                    if !kept.is_empty() {
                        blocks.push(ToolResultContent::Text(Text::new(kept)));
                    }
                }
            }
        }
    }
    let note =
        format!("… (tool output truncated: {omitted} chars omitted to fit the context budget)");
    match blocks.iter_mut().rev().find_map(|block| match block {
        ToolResultContent::Text(text) => Some(text),
        _ => None,
    }) {
        Some(text) => {
            if !text.text.is_empty() {
                text.text.push('\n');
            }
            text.text.push_str(&note);
        }
        None => blocks.push(ToolResultContent::Text(Text::new(note))),
    }
    ToolOutput::content(blocks).ok()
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
    let kept = shuvarie_types::text::char_prefix(text, cap);
    Some(format!(
        "{kept}\n… (tool output truncated: {omitted} chars omitted to fit the context budget)"
    ))
}

/// Tools whose output is not re-derivable and so is never pruned: an answer the
/// user gave, and the task list the turn is tracked by. Everything else — a file
/// read, a search, a command's output — can be had again by running the call.
const PROTECTED_TOOLS: &[&str] = &["question", "todo"];

/// Replace stale tool output in `history` with a skeleton, returning how many
/// tokens that freed.
///
/// The policy is sized from the model's window: it does nothing until the
/// transcript is most of what a request may read, keeps the recent turns intact,
/// and advances in batches so an intermediate turn sends a byte-identical prefix
/// and the provider's prompt cache survives.
pub fn tool_outputs(history: &mut [Message], window: u64) -> u64 {
    // An unknown window says nothing about how much room there is, so nothing is
    // reclaimed: `for_window(0)` returns the plain policy, which clears at any
    // size and protects no turn — the one behaviour a model with no known limit
    // must never get.
    if window == 0 {
        return 0;
    }
    let mut policy = ClearToolOutputs::for_window(window);
    policy.protected_tools = PROTECTED_TOOLS
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    // The clearing works on shared messages, which is how a history is held while
    // a run borrows it; a request built here owns its own, so it is wrapped, pruned
    // and unwrapped again, cloning only what actually changed.
    let mut wrapped: Vec<Arc<Message>> = history.iter().cloned().map(Arc::new).collect();
    let freed = policy.clear(&mut wrapped);
    if freed.tokens == 0 {
        return 0;
    }
    for (slot, message) in history.iter_mut().zip(wrapped) {
        *slot = Arc::unwrap_or_clone(message);
    }
    u64::try_from(freed.tokens).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
