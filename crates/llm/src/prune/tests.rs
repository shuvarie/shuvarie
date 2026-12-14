use super::*;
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
