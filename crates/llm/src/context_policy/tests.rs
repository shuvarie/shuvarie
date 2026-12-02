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
    let hook = CompactionHook::new(1_000, 0).seeded(usage(50_000), 10_000);
    assert_eq!(hook.last_request_tokens(), 0);

    let hook = CompactionHook::new(1_000, 0).seeded(usage(900), 10_000);
    assert_eq!(hook.last_request_tokens(), 900);
}

#[test]
fn a_seed_with_no_reported_count_is_ignored() {
    let hook = CompactionHook::new(1_000, 0).seeded(Usage::default(), 10_000);
    assert_eq!(hook.last_request_tokens(), 0);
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
        .add_hook(CompactionHook::new(10, 0).seeded(usage(40), 50))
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
        .add_hook(CompactionHook::new(10, 0))
        .build();
    let response = agent.prompt("hello").run().await.expect("runs");
    assert!(!response.messages.is_empty());
    let _ = Arc::new(());
}
