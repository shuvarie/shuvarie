//! Freeing the window from output no longer worth carrying.
//!
//! Tool output is the largest and least durable thing a session sends: one file
//! read or MCP response can be tens of thousands of tokens that matter for a step
//! and then sit in the window for the rest of the session. Pruning replaces the
//! body of those results with a one-line skeleton that names what ran and how much
//! went, and leaves the call in place — so the model still knows what it already
//! tried and can run it again.
//!
//! This is a view decision and nothing more: the stored session keeps every
//! output, the UI still shows it, and a later compaction reads the full text.
//! Only the request is smaller.

use std::sync::Arc;

use riglite::memory::ClearToolOutputs;
use riglite::message::Message;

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
