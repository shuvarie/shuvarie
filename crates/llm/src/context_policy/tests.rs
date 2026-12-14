use super::*;
use riglite::agent::AgentBuilder;
use riglite::completion::Usage;
use riglite::context::{Budget, ContextHook};
use riglite::test_utils::{MockCompletionModel, MockTurn};
use std::sync::Arc;

fn usage(input: u64) -> Usage {
    Usage::new().input_tokens(input)
}

#[test]
fn the_measured_trigger_ignores_an_aggregate_seed() {
    // No single request reads more than the window, so a larger stored figure
    // describes a whole run. Arming the stop from it would stop every
    // resumption of that conversation.
    let hook = CompactionHook::new(10_000, 0, 0).seeded(usage(50_000), 10_000);
    assert_eq!(hook.last_request_tokens(), 0);

    let hook = CompactionHook::new(10_000, 0, 0).seeded(usage(900), 10_000);
    assert_eq!(hook.last_request_tokens(), 900);
}

#[test]
fn a_seed_with_no_reported_count_is_ignored() {
    let hook = CompactionHook::new(10_000, 0, 0).seeded(Usage::default(), 10_000);
    assert_eq!(hook.last_request_tokens(), 0);
}

/// The reserve follows the window: twenty percent of a small one, a fixed
/// twenty thousand above the large-window threshold.
#[test]
fn the_reserve_follows_the_window() {
    assert_eq!(CompactionHook::new(100_000, 0, 0).reserve_tokens(), 20_000);
    assert_eq!(CompactionHook::new(600_000, 0, 0).reserve_tokens(), 20_000);
    assert_eq!(CompactionHook::new(50_000, 0, 0).reserve_tokens(), 10_000);
}

/// A configured reserve replaces the derived one, which is how a user's own
/// threshold keeps meaning what it said.
#[test]
fn a_configured_reserve_replaces_the_derived_one() {
    let hook = CompactionHook::new(100_000, 5_000, 0);
    assert_eq!(hook.reserve_tokens(), 5_000);
}

/// An unknown window never compacts: a custom or local model must not be
/// summarized away on its first turn.
#[test]
fn an_unknown_window_never_triggers() {
    let hook = CompactionHook::new(0, 0, 0).seeded(usage(1_000_000), 0);
    assert!(!hook.should_compact());
}

/// The pending completion brings the cliff edge closer: a provider rejects a
/// request whose prompt plus `max_tokens` exceeds the window.
#[test]
fn a_pending_completion_moves_the_trigger() {
    let at = |max_output| {
        CompactionHook::new(100_000, 0, 0)
            .with_max_output_tokens(max_output)
            .seeded(usage(75_000), 100_000)
            .should_compact()
    };
    assert!(!at(0), "75k of 100k leaves the derived 20k free");
    assert!(at(25_000), "a 25k completion no longer fits");
}

#[test]
fn the_output_cap_leaves_text_that_fits_alone() {
    assert_eq!(truncate("short", 100), None);
    assert_eq!(truncate("exactly ten", 11), None);
    // A disabled cap truncates nothing.
    assert_eq!(truncate(&"x".repeat(1_000), 0), None);
}

#[test]
fn the_output_cap_names_what_it_left_out() {
    let text = "x".repeat(100);
    let cut = truncate(&text, 40).expect("oversized text is cut");
    assert!(cut.starts_with(&"x".repeat(40)));
    assert!(
        cut.contains("60 chars omitted"),
        "the note counts the rest: {cut}"
    );
}

#[tokio::test]
async fn a_conversation_over_budget_stops_before_the_next_call() {
    // The measured trigger fires on real usage, so the run stops with a typed
    // overflow the caller compacts on.
    let model = MockCompletionModel::from_turns([MockTurn::text("first")]);
    let budget = Budget::new(50).reserved(0);
    let agent = AgentBuilder::new(model)
        .add_hook(ContextHook::new(budget))
        .add_hook(CompactionHook::new(50, 0, 0).seeded(usage(40), 50))
        .build();
    let error = agent.prompt("hello").run().await.expect_err("stops");
    let riglite::agent::completion::PromptError::Cancelled { kind, .. } = &error else {
        panic!("a stop carries its kind, got {error:?}");
    };
    assert_eq!(*kind, ErrorKind::ContextOverflow);
}

#[tokio::test]
async fn a_conversation_inside_the_budget_runs() {
    let model = MockCompletionModel::from_turns([MockTurn::text("answer")]);
    let agent = AgentBuilder::new(model)
        .add_hook(CompactionHook::new(10, 0, 0))
        .build();
    let response = agent.prompt("hello").run().await.expect("runs");
    assert!(!response.messages.is_empty());
    let _ = Arc::new(());
}
