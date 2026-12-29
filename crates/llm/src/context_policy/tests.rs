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

// --- Pruning old tool output ---

use riglite::message::{
    AssistantMessage, CallId, ToolCall, ToolFunction, ToolName, ToolResult, ToolResultContent,
    UserContent,
};

fn call(id: &str, tool: &str) -> Message {
    Message::Assistant(AssistantMessage::new(vec![
        riglite::message::AssistantContent::ToolCall(ToolCall::new(
            CallId::from_wire(id),
            ToolFunction::new(
                ToolName::new(tool).expect("a tool name"),
                serde_json::json!({}),
            ),
        )),
    ]))
}

fn result(id: &str, tool: &str, output: &str) -> Message {
    Message::User {
        content: vec![UserContent::ToolResult(ToolResult {
            is_error: false,
            call: CallId::from_wire(id),
            name: ToolName::new(tool).expect("a tool name"),
            content: vec![ToolResultContent::text(output)],
        })],
    }
}

/// A transcript big enough that the policy stops waiting for room, ending with
/// the reply the model must answer. The last two turns are the working set, so
/// only the first turn's output is eligible.
fn session(size: usize) -> Vec<Message> {
    let big = "x".repeat(size);
    vec![
        Message::user("first"),
        call("1", "read_file"),
        result("1", "read_file", &big),
        Message::user("second"),
        call("2", "run_shell"),
        result("2", "run_shell", &big),
        Message::user("third"),
        Message::assistant("done"),
    ]
}

/// Output that can be had again by running the call goes; the call itself stays,
/// so the model still knows what it already tried.
#[test]
fn stale_output_becomes_a_skeleton_naming_the_call() {
    // Two 40k-token outputs over a 65k window: past the point where clearing
    // starts, and the newest one is inside the protected turns.
    let mut history = session(160_000);
    let freed = tool_outputs(&mut history, 65_536);
    assert!(freed > 0, "a full window prunes stale output");
    let Message::User { content } = &history[2] else {
        panic!("a user message");
    };
    let Some(UserContent::ToolResult(cleared)) = content.first() else {
        panic!("a tool result");
    };
    let text = cleared
        .content
        .first()
        .and_then(ToolResultContent::as_text)
        .unwrap_or_default();
    assert!(text.starts_with(ClearToolOutputs::MARKER), "{text}");
    assert!(text.contains("`read_file`"), "names the call: {text}");
    // The newest turn's output is untouched.
    let Message::User { content } = &history[5] else {
        panic!("a user message");
    };
    let Some(UserContent::ToolResult(kept)) = content.first() else {
        panic!("a tool result");
    };
    assert_eq!(
        kept.content.first().and_then(ToolResultContent::as_text),
        Some(&"x".repeat(160_000)[..])
    );
}

/// A window with room is left alone: rewriting history costs a prompt-cache miss
/// that a small saving does not pay for.
#[test]
fn a_short_session_is_left_alone() {
    let mut history = session(400);
    assert_eq!(tool_outputs(&mut history, 600_000), 0);
}

/// An unknown window says nothing about how much room there is. The plain policy
/// it would otherwise fall back to clears at any size and protects no turn —
/// exactly the behaviour a model with no known limit must never get.
#[test]
fn an_unknown_window_prunes_nothing() {
    let mut history = session(160_000);
    let before = format!("{history:?}");
    assert_eq!(tool_outputs(&mut history, 0), 0);
    assert_eq!(format!("{history:?}"), before, "the history is untouched");
}

/// What the user answered and the task list the turn is tracked by cannot be had
/// again, so neither is pruned whatever it costs — even old enough to be outside
/// the protected turns.
#[test]
fn an_answer_and_a_todo_list_are_never_pruned() {
    let big = "x".repeat(160_000);
    let mut history = vec![
        Message::user("a"),
        call("1", "read_file"),
        result("1", "read_file", &big),
        call("2", "question"),
        result("2", "question", &big),
        Message::user("b"),
        call("3", "todo"),
        result("3", "todo", &big),
        Message::user("c"),
        call("4", "read_file"),
        result("4", "read_file", &big),
        Message::assistant("done"),
    ];
    assert!(
        tool_outputs(&mut history, 65_536) > 0,
        "the old read is pruned"
    );
    let text_at = |history: &[Message], at: usize| -> String {
        let Message::User { content } = &history[at] else {
            panic!("a user message");
        };
        let Some(UserContent::ToolResult(result)) = content.first() else {
            panic!("a tool result");
        };
        result
            .content
            .first()
            .and_then(ToolResultContent::as_text)
            .unwrap_or_default()
            .to_string()
    };
    // The old read went; the answer the user gave beside it did not, though it is
    // just as old and just as large.
    assert!(text_at(&history, 2).starts_with(ClearToolOutputs::MARKER));
    assert!(!text_at(&history, 4).starts_with(ClearToolOutputs::MARKER));
}

// --- The output cap keeps tool-result images ---

fn image_block() -> ToolResultContent {
    ToolResultContent::image_base64(
        "a".repeat(200_000),
        Some(riglite::message::ImageMediaType::PNG),
        None,
    )
}

/// A short note beside an image is not "over the cap" because the image's
/// base64 serialization is long: `render()` counted the payload and dropped
/// the image block on the way out.
#[test]
fn a_tool_result_image_is_not_counted_as_text() {
    let output = ToolOutput::content(vec![
        ToolResultContent::text("Returned image shot.png: image/png, 150 KB"),
        image_block(),
    ])
    .expect("content");
    assert_eq!(cap_output(&output, 16_000), None);
}

/// When the text around an image does exceed the cap, the text is cut and the
/// image block survives.
#[test]
fn oversized_text_around_an_image_is_cut_and_the_image_kept() {
    let output = ToolOutput::content(vec![
        ToolResultContent::text("x".repeat(20_000)),
        image_block(),
    ])
    .expect("content");
    let capped = cap_output(&output, 16_000).expect("text over the cap is cut");
    let content = capped.as_content();
    assert!(
        content
            .iter()
            .any(|block| matches!(block, ToolResultContent::Image(_))),
        "the image block is kept"
    );
    let text = content
        .iter()
        .find_map(ToolResultContent::as_text)
        .expect("capped text");
    assert!(text.starts_with(&"x".repeat(16_000)));
    assert!(text.contains("4000 chars omitted"), "{text}");
}
