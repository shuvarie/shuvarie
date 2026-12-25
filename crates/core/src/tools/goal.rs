//! The `goal` agent tool: the interface through which the agent reads, closes,
//! or cancels the conversation's active `/goal`.
//!
//! The tool is offered only while a goal is active, and the context it carries
//! is bound to the goal id the turn's roster was built under: a turn whose goal
//! was replaced by a newer `/goal` mid-flight cannot close the replacement.
//! Closing or cancelling broadcasts [`crate::Event::GoalChanged`] so the TUI's
//! indicator and sidebar follow the board without waiting for the turn to end.

use serde_json::{Value, json};
use shuvarie_llm::{Tool, ToolContext, ToolExecutionError, ToolOutput};

use crate::Event;
use crate::goal::{self, GoalStatus, SharedGoal};

/// The agent-facing tool name.
pub const TOOL_NAME: &str = "goal";

/// What the `goal` tool is wired to for one turn: the conversation's shared
/// board, the active goal this turn runs under, and the event channel board
/// changes are broadcast on.
#[derive(Clone)]
pub struct GoalContext {
    pub state: SharedGoal,
    pub goal_id: u64,
    pub event_tx: tokio::sync::mpsc::Sender<Event>,
}

pub struct GoalTool {
    ctx: GoalContext,
}

impl GoalTool {
    pub fn new(ctx: GoalContext) -> Self {
        Self { ctx }
    }

    /// Broadcast the board's current goals to the UI.
    async fn broadcast(&self) {
        let _ = self
            .ctx
            .event_tx
            .send(Event::GoalChanged {
                goals: self.ctx.state.goals(),
            })
            .await;
    }
}

/// Parse one operation out of the tool arguments.
fn parse_call(args: &Value) -> Result<(&str, Option<String>), String> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .ok_or("missing string argument 'op'")?;
    if !matches!(op, "status" | "complete" | "cancel") {
        return Err(format!(
            "unknown op '{op}' (expected status, complete, or cancel)"
        ));
    }
    let summary = match args.get("summary") {
        Some(Value::String(raw)) => Some(raw.trim().to_string()),
        Some(Value::Null) | None => None,
        Some(_) => return Err("argument 'summary' must be a string".into()),
    };
    Ok((op, summary))
}

impl Tool for GoalTool {
    const NAME: &'static str = TOOL_NAME;

    type Args = Value;
    type Output = ToolOutput;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Close or inspect the conversation's active goal (`/goal`). The goal is a long-running \
         objective the user set; you are in goal mode while it is active, and a stop hook blocks \
         your turn from ending until the goal is completed or cancelled. Call op \"complete\" only \
         when every deliverable the goal names has been verified against concrete evidence from \
         this session (file contents, test or build output, command output) — pass a summary \
         naming that evidence per deliverable — and then give your final reply. Call op \"cancel\" \
         when the user explicitly asks you to stop or abandon the goal, and end your turn \
         normally. Call op \"status\" to re-read the active goal and the conversation's goal \
         history without changing anything."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["status", "complete", "cancel"],
                    "description": "Operation to perform: status (read the goal and history), complete (every deliverable verified), or cancel (the user asked to stop)"
                },
                "summary": {
                    "type": "string",
                    "description": "For complete: the evidence for each deliverable. For cancel: why the goal is being abandoned. Optional for status."
                }
            },
            "required": ["op"]
        })
    }

    async fn call(
        &self,
        _ctx: &mut ToolContext,
        args: Value,
    ) -> Result<ToolOutput, ToolExecutionError> {
        let (op, summary) = parse_call(&args).map_err(ToolExecutionError::other)?;
        let now = goal::now_ms();
        match op {
            "status" => {
                let board = self.ctx.state.board();
                Ok(ToolOutput::text(goal::render_board(&board, now)))
            }
            "complete" | "cancel" => {
                let status = if op == "complete" {
                    GoalStatus::Completed
                } else {
                    GoalStatus::Cancelled
                };
                let closed = self
                    .ctx
                    .state
                    .finish(self.ctx.goal_id, status, summary)
                    .map_err(ToolExecutionError::other)?;
                self.broadcast().await;
                let board = self.ctx.state.board();
                let heading = match closed.status {
                    GoalStatus::Completed => "Goal completed.",
                    _ => "Goal cancelled.",
                };
                Ok(ToolOutput::text(format!(
                    "{heading}\n\n{}",
                    goal::render_board(&board, now)
                )))
            }
            other => Err(ToolExecutionError::other(format!(
                "unknown op '{other}' (expected status, complete, or cancel)"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(started: bool) -> (GoalTool, tokio::sync::mpsc::Receiver<Event>) {
        let (event_tx, event_rx) = tokio::sync::mpsc::channel::<Event>(8);
        let state = SharedGoal::new();
        let goal_id = if started {
            state
                .start("Make the build green".into(), goal::now_ms())
                .id
        } else {
            0
        };
        (
            GoalTool::new(GoalContext {
                state,
                goal_id,
                event_tx,
            }),
            event_rx,
        )
    }

    #[tokio::test]
    async fn complete_closes_the_goal_and_broadcasts_it() {
        let (tool, mut events) = tool(true);
        let mut ctx = ToolContext::new();
        let output = tool
            .call(
                &mut ctx,
                json!({ "op": "complete", "summary": "cargo test: 214 passed" }),
            )
            .await
            .unwrap();
        assert!(
            output.as_text().unwrap().contains("Goal completed."),
            "{}",
            output.as_text().unwrap()
        );
        assert!(
            output.as_text().unwrap().contains("cargo test: 214 passed"),
            "{}",
            output.as_text().unwrap()
        );
        match events.recv().await {
            Some(Event::GoalChanged { goals }) => {
                assert_eq!(goals.len(), 1);
                assert_eq!(goals[0].status, GoalStatus::Completed);
            }
            other => panic!("expected GoalChanged, got {other:?}"),
        }
        assert!(
            tool.ctx.state.active().is_none(),
            "the goal ended, so the stop hook will not continue"
        );
    }

    #[tokio::test]
    async fn cancel_closes_the_goal_and_broadcasts_it() {
        let (tool, mut events) = tool(true);
        let mut ctx = ToolContext::new();
        let output = tool
            .call(
                &mut ctx,
                json!({ "op": "cancel", "summary": "user said stop" }),
            )
            .await
            .unwrap();
        assert!(
            output.as_text().unwrap().contains("Goal cancelled."),
            "{}",
            output.as_text().unwrap()
        );
        assert!(
            output.as_text().unwrap().contains("user said stop"),
            "{}",
            output.as_text().unwrap()
        );
        match events.recv().await {
            Some(Event::GoalChanged { goals }) => {
                assert_eq!(goals[0].status, GoalStatus::Cancelled);
            }
            other => panic!("expected GoalChanged, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn status_reports_the_goal_without_changing_it() {
        let (tool, mut events) = tool(true);
        let mut ctx = ToolContext::new();
        let output = tool
            .call(&mut ctx, json!({ "op": "status" }))
            .await
            .unwrap();
        assert!(
            output.as_text().unwrap().contains("Make the build green"),
            "{}",
            output.as_text().unwrap()
        );
        assert!(
            output.as_text().unwrap().contains("Active goal: #1"),
            "{}",
            output.as_text().unwrap()
        );
        assert!(events.try_recv().is_err(), "status broadcasts nothing");
        assert!(tool.ctx.state.active().is_some());
    }

    #[tokio::test]
    async fn closing_with_no_active_goal_is_an_error() {
        let (tool, mut events) = tool(false);
        let mut ctx = ToolContext::new();
        let error = tool
            .call(&mut ctx, json!({ "op": "complete" }))
            .await
            .unwrap_err();
        assert!(
            format!("{error}").contains("no active goal"),
            "unexpected error: {error}"
        );
        assert!(
            events.try_recv().is_err(),
            "a failed call broadcasts nothing"
        );
    }

    #[tokio::test]
    async fn a_stale_goal_id_cannot_close_the_replacement_goal() {
        let (tool, mut events) = tool(true);
        // A newer /goal replaced the one this turn was offered under.
        let second = tool
            .ctx
            .state
            .start("Something else".into(), goal::now_ms());
        let mut ctx = ToolContext::new();
        let error = tool
            .call(&mut ctx, json!({ "op": "complete" }))
            .await
            .unwrap_err();
        assert!(
            format!("{error}").contains("no longer active"),
            "unexpected error: {error}"
        );
        assert_eq!(
            tool.ctx.state.active().map(|goal| goal.id),
            Some(second.id),
            "the replacement goal stays active"
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn parse_call_rejects_bad_ops_and_summary_types() {
        assert!(parse_call(&json!({})).is_err());
        assert!(parse_call(&json!({ "op": "reset" })).is_err());
        assert!(parse_call(&json!({ "op": "complete", "summary": 3 })).is_err());
        assert_eq!(
            parse_call(&json!({ "op": "complete", "summary": " ok " })).unwrap(),
            ("complete", Some("ok".to_string()))
        );
        assert_eq!(
            parse_call(&json!({ "op": "status" })).unwrap(),
            ("status", None)
        );
    }
}
