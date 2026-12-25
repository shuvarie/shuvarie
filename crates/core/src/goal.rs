//! Goal mode (`/goal <objective>`): a conversation's long-running objective and
//! the state behind the stop hook that keeps the agent working on it.
//!
//! A conversation has at most one active goal. `/goal <objective>` starts one —
//! cancelling whichever goal was active before — and from then on every turn
//! runs under the `GOAL_NOTE` preamble with the `goal` tool offered. When the
//! agent tries to end its turn while the goal is still active, the core's stop
//! hook blocks the stop: it bumps the goal's continuation count and starts
//! another turn with a reminder to audit its work and continue. The goal ends
//! only when the agent closes it through the tool — `complete` once every
//! deliverable is verified against concrete evidence, or `cancel` when the user
//! explicitly asked it to stop — or when a new `/goal` replaces it.
//!
//! The board lives in the core task's memory, shared with the `goal` tool so a
//! call during a turn moves the same state the run loop reads when the turn
//! finishes. It is not persisted: a conversation loaded from storage starts
//! with no goals (the `/goal` prompt remains in its transcript like any other
//! user message).

use std::sync::{Arc, Mutex};

/// Where one goal stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalStatus {
    /// The goal is in force: the stop hook keeps the agent working on it.
    Active,
    /// The agent declared it fulfilled, with the evidence recorded.
    Completed,
    /// The goal was abandoned: replaced by a new `/goal`, or cancelled by the
    /// agent because the user asked it to stop.
    Cancelled,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GoalStatus::Active => "Active",
            GoalStatus::Completed => "Completed",
            GoalStatus::Cancelled => "Cancelled",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, GoalStatus::Active)
    }
}

/// One goal of a conversation, as the core tracks it and the UI renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Goal {
    /// Monotonic id within the conversation; the `goal` tool is bound to the
    /// id it was offered under, so a stale turn's call cannot close a newer
    /// goal.
    pub id: u64,
    /// The objective text the user gave after `/goal`.
    pub objective: String,
    pub status: GoalStatus,
    /// The evidence (completion) or reason (cancellation) the agent recorded.
    pub summary: Option<String>,
    /// How many stop-hook continuations the goal has had.
    pub continuations: u32,
    /// When the goal started, in milliseconds since the Unix epoch.
    pub started_ms: i64,
}

/// A conversation's goals, oldest first. At most one is active.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoalBoard {
    goals: Vec<Goal>,
}

impl GoalBoard {
    pub fn goals(&self) -> &[Goal] {
        &self.goals
    }

    /// The active goal, if any.
    pub fn active(&self) -> Option<&Goal> {
        self.goals.iter().rev().find(|goal| goal.status.is_active())
    }

    /// Start a new goal: any active goal is cancelled first (only one goal is
    /// active at a time in a conversation). Returns the new goal.
    pub fn start(&mut self, objective: String, now_ms: i64) -> Goal {
        if let Some(active) = self
            .goals
            .iter_mut()
            .rev()
            .find(|goal| goal.status.is_active())
        {
            active.status = GoalStatus::Cancelled;
            if active.summary.is_none() {
                active.summary = Some("replaced by a new goal".to_string());
            }
        }
        let id = self.goals.last().map_or(1, |goal| goal.id + 1);
        let goal = Goal {
            id,
            objective,
            status: GoalStatus::Active,
            summary: None,
            continuations: 0,
            started_ms: now_ms,
        };
        self.goals.push(goal.clone());
        goal
    }

    /// Record one stop-hook continuation of the active goal. `None` when no
    /// goal is active.
    pub fn bump_continuation(&mut self) -> Option<Goal> {
        let active = self
            .goals
            .iter_mut()
            .rev()
            .find(|goal| goal.status.is_active())?;
        active.continuations += 1;
        Some(active.clone())
    }

    /// Close the active goal `id` as `status` (`Completed` or `Cancelled`),
    /// recording the agent's `summary`.
    pub fn finish(
        &mut self,
        id: u64,
        status: GoalStatus,
        summary: Option<String>,
    ) -> Result<Goal, String> {
        debug_assert!(!status.is_active(), "finish closes a goal");
        let Some(active) = self
            .goals
            .iter_mut()
            .rev()
            .find(|goal| goal.status.is_active())
        else {
            return Err("there is no active goal".to_string());
        };
        if active.id != id {
            return Err("that goal is no longer active (a newer /goal replaced it)".to_string());
        }
        active.status = status;
        active.summary = summary.filter(|summary| !summary.trim().is_empty());
        Ok(active.clone())
    }

    /// Drop every goal (the conversation was reset or another session loaded).
    pub fn clear(&mut self) {
        self.goals.clear();
    }
}

/// Shared goal state between the core run loop and the `goal` tool. Cloning
/// shares the same board.
#[derive(Debug, Clone, Default)]
pub struct SharedGoal(Arc<Mutex<GoalBoard>>);

impl SharedGoal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn board(&self) -> GoalBoard {
        self.0.lock().unwrap().clone()
    }

    pub fn goals(&self) -> Vec<Goal> {
        self.0.lock().unwrap().goals().to_vec()
    }

    pub fn active(&self) -> Option<Goal> {
        self.0.lock().unwrap().active().cloned()
    }

    pub fn start(&self, objective: String, now_ms: i64) -> Goal {
        self.0.lock().unwrap().start(objective, now_ms)
    }

    pub fn bump_continuation(&self) -> Option<Goal> {
        self.0.lock().unwrap().bump_continuation()
    }

    pub fn finish(
        &self,
        id: u64,
        status: GoalStatus,
        summary: Option<String>,
    ) -> Result<Goal, String> {
        self.0.lock().unwrap().finish(id, status, summary)
    }

    pub fn complete(&self, id: u64, summary: Option<String>) -> Result<Goal, String> {
        self.finish(id, GoalStatus::Completed, summary)
    }

    pub fn cancel(&self, id: u64, summary: Option<String>) -> Result<Goal, String> {
        self.finish(id, GoalStatus::Cancelled, summary)
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

/// Milliseconds since the Unix epoch, the clock the goal board stamps with.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A compact elapsed span for the goal indicator and the stop-hook reminder:
/// `42s`, `12m`, `1h 4m`.
pub fn format_elapsed(ms: i64) -> String {
    let secs = (ms.max(0) / 1000) as u64;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// The reminder the stop hook starts the next turn with: the agent tried to end
/// its turn while the goal is still active, so it is told how long the goal has
/// run, how many continuations it has had, and to audit its own work against
/// concrete evidence before concluding again.
pub fn stop_hook_reminder(goal: &Goal, now_ms: i64) -> String {
    let elapsed = format_elapsed(now_ms - goal.started_ms);
    let check = goal.continuations.max(1);
    format!(
        "[goal check #{check} — {elapsed} elapsed]\n\n\
         Your last turn ended while the goal is still active. Do not stop yet.\n\n\
         Original goal:\n{objective}\n\n\
         Re-read the goal above and build a checklist of every deliverable it names. For each \
         one, confirm it against real evidence from this session — file contents you actually \
         read, test or build output you actually ran, command output you actually saw — rather \
         than assuming effort equals completion. Fix or verify anything still missing, then \
         continue the work.\n\n\
         Call the `goal` tool with op \"complete\" and a summary naming the evidence for each \
         deliverable only once every one of them is verified; then give your final reply. If \
         the user asked you to stop or abandon the goal, call the `goal` tool with op \"cancel\" \
         instead.",
        objective = goal.objective,
    )
}

/// One goal rendered for the `goal` tool output (and the reminder-free status
/// view): `#1 [Active] objective (2 continuations, 3m)` plus the summary line
/// when one was recorded.
pub fn render_goal(goal: &Goal, now_ms: i64) -> String {
    let mut line = format!("#{} [{}] {}", goal.id, goal.status.as_str(), goal.objective);
    let mut details = Vec::new();
    if goal.status.is_active() {
        details.push(format!(
            "{} elapsed",
            format_elapsed(now_ms - goal.started_ms)
        ));
        if goal.continuations > 0 {
            details.push(format!("{} continuation(s)", goal.continuations));
        }
    }
    if !details.is_empty() {
        line.push_str(&format!(" ({})", details.join(", ")));
    }
    if let Some(summary) = &goal.summary {
        line.push_str(&format!("\n    {summary}"));
    }
    line
}

/// The whole board rendered for the `goal` tool's `status` op.
pub fn render_board(board: &GoalBoard, now_ms: i64) -> String {
    if board.goals().is_empty() {
        return "No goals in this conversation.".to_string();
    }
    let active = board
        .active()
        .map(|goal| format!("Active goal: #{} — {}", goal.id, goal.objective))
        .unwrap_or_else(|| "No active goal.".to_string());
    let mut out = vec![active, String::new(), "Goals:".to_string()];
    for goal in board.goals() {
        out.push(format!("  {}", render_goal(goal, now_ms)));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started_board() -> GoalBoard {
        let mut board = GoalBoard::default();
        board.start("Fix the failing tests".into(), 1_000);
        board
    }

    #[test]
    fn start_makes_the_new_goal_active() {
        let board = started_board();
        let active = board.active().expect("a goal is active");
        assert_eq!(active.id, 1);
        assert_eq!(active.objective, "Fix the failing tests");
        assert_eq!(active.status, GoalStatus::Active);
        assert_eq!(active.continuations, 0);
        assert!(active.summary.is_none());
    }

    #[test]
    fn starting_a_new_goal_cancels_the_active_one() {
        let mut board = started_board();
        let second = board.start("Then tidy the docs".into(), 2_000);
        assert_eq!(second.id, 2);
        let goals = board.goals();
        assert_eq!(goals.len(), 2);
        assert_eq!(goals[0].status, GoalStatus::Cancelled);
        assert_eq!(goals[0].summary.as_deref(), Some("replaced by a new goal"));
        assert_eq!(goals[1].status, GoalStatus::Active);
        assert_eq!(board.active().map(|goal| goal.id), Some(2));
    }

    #[test]
    fn bump_continuation_counts_on_the_active_goal_only() {
        let mut board = started_board();
        board.start("Second".into(), 2_000);
        assert_eq!(board.bump_continuation().map(|goal| goal.id), Some(2));
        assert_eq!(
            board.bump_continuation().map(|goal| goal.continuations),
            Some(2)
        );
        assert_eq!(board.goals()[0].continuations, 0);
    }

    #[test]
    fn complete_records_the_evidence_and_ends_the_goal() {
        let mut board = started_board();
        let done = board
            .finish(1, GoalStatus::Completed, Some("cargo test passes".into()))
            .unwrap();
        assert_eq!(done.status, GoalStatus::Completed);
        assert_eq!(done.summary.as_deref(), Some("cargo test passes"));
        assert!(board.active().is_none());
        assert!(board.bump_continuation().is_none());
    }

    #[test]
    fn cancel_records_the_reason() {
        let mut board = started_board();
        let cancelled = board
            .finish(1, GoalStatus::Cancelled, Some("user asked to stop".into()))
            .unwrap();
        assert_eq!(cancelled.status, GoalStatus::Cancelled);
        assert_eq!(cancelled.summary.as_deref(), Some("user asked to stop"));
    }

    #[test]
    fn finish_refuses_a_stale_goal_id_or_no_active_goal() {
        let mut board = GoalBoard::default();
        assert!(board.finish(1, GoalStatus::Completed, None).is_err());
        board.start("First".into(), 1_000);
        board.start("Second".into(), 2_000);
        assert!(
            board.finish(1, GoalStatus::Completed, None).is_err(),
            "the tool the first goal offered cannot close the replacement"
        );
        assert_eq!(board.active().map(|goal| goal.id), Some(2));
    }

    #[test]
    fn finish_drops_a_blank_summary() {
        let mut board = started_board();
        let done = board
            .finish(1, GoalStatus::Completed, Some("   ".into()))
            .unwrap();
        assert!(done.summary.is_none());
    }

    #[test]
    fn clear_drops_every_goal() {
        let mut board = started_board();
        board.start("Second".into(), 2_000);
        board.clear();
        assert!(board.goals().is_empty());
        assert!(board.active().is_none());
    }

    #[test]
    fn format_elapsed_reads_seconds_minutes_and_hours() {
        assert_eq!(format_elapsed(0), "0s");
        assert_eq!(format_elapsed(42_000), "42s");
        assert_eq!(format_elapsed(59_999), "59s");
        assert_eq!(format_elapsed(60_000), "1m");
        assert_eq!(format_elapsed(12 * 60_000 + 30_000), "12m");
        assert_eq!(format_elapsed(3600_000 + 4 * 60_000), "1h 4m");
    }

    #[test]
    fn stop_hook_reminder_carries_the_objective_time_and_count() {
        let goal = Goal {
            id: 3,
            objective: "Migrate the auth package".into(),
            status: GoalStatus::Active,
            summary: None,
            continuations: 2,
            started_ms: 10_000,
        };
        let reminder = stop_hook_reminder(&goal, 10_000 + 5 * 60_000);
        assert!(reminder.contains("goal check #2"), "{reminder}");
        assert!(reminder.contains("5m elapsed"), "{reminder}");
        assert!(reminder.contains("Migrate the auth package"), "{reminder}");
        assert!(reminder.contains("op \"complete\""), "{reminder}");
        assert!(reminder.contains("op \"cancel\""), "{reminder}");
    }

    #[test]
    fn render_board_lists_the_active_goal_and_history() {
        let mut board = started_board();
        board
            .finish(1, GoalStatus::Completed, Some("tests green".into()))
            .unwrap();
        board.start("Tidy the docs".into(), 120_000);
        let text = render_board(&board, 120_000 + 3 * 60_000);
        assert!(text.contains("Active goal: #2 — Tidy the docs"), "{text}");
        assert!(
            text.contains("#1 [Completed] Fix the failing tests"),
            "{text}"
        );
        assert!(text.contains("tests green"), "{text}");
        assert!(
            text.contains("#2 [Active] Tidy the docs (3m elapsed)"),
            "{text}"
        );
    }

    #[test]
    fn render_board_of_no_goals_says_so() {
        assert_eq!(
            render_board(&GoalBoard::default(), 0),
            "No goals in this conversation."
        );
    }
}
