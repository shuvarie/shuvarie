use super::*;

impl CoreCtx {
    /// Broadcast the conversation's goal board to the UI.
    pub(super) async fn emit_goal_changed(&self) {
        let _ = self
            .event_tx
            .send(Event::GoalChanged {
                goals: self.goal.goals(),
            })
            .await;
    }

    /// Start (or replace) the conversation's active goal and broadcast it.
    /// Returns the user prompt the goal turn is sent with: `/goal <objective>`
    /// — the command as the user typed it, so the transcript and the model
    /// both see that the request is a goal.
    pub(super) async fn start_goal(&mut self, objective: &str) -> String {
        let objective = objective.trim();
        self.goal
            .start(objective.to_string(), crate::goal::now_ms());
        self.emit_goal_changed().await;
        format!("/goal {objective}")
    }

    /// The end-of-turn stop hook: a turn that ended normally while a goal is
    /// still active does not end the work. Records a continuation, broadcasts
    /// the bumped count, and returns the reminder the next turn starts with.
    /// `None` when no goal is active — the agent closed it during the turn, or
    /// there never was one — so the conversation stays idle.
    pub(super) async fn goal_stop_hook(&mut self) -> Option<String> {
        let now = crate::goal::now_ms();
        let goal = self.goal.bump_continuation()?;
        self.emit_goal_changed().await;
        Some(crate::goal::stop_hook_reminder(&goal, now))
    }

    /// Drop the conversation's goals (a session reset or a loaded session's
    /// fresh start) and broadcast the empty board.
    pub(super) async fn clear_goal(&mut self) {
        self.goal.clear();
        self.emit_goal_changed().await;
    }

    /// The `goal` tool's wiring for this turn, `None` when no goal is active:
    /// bound to the active goal's id so a turn whose goal was replaced
    /// mid-flight cannot close the replacement.
    pub(super) fn goal_tool_context(&self) -> Option<crate::tools::goal::GoalContext> {
        let active = self.goal.active()?;
        Some(crate::tools::goal::GoalContext {
            state: self.goal.clone(),
            goal_id: active.id,
            event_tx: self.event_tx.clone(),
        })
    }
}
