# Goal mode (`/goal`)

`/goal <objective>` puts a conversation in **goal mode** for a long-running
objective: the agent keeps working, verifying, and fixing until it is confident
the goal is fulfilled, instead of yielding back after each intermediate step.

Goal mode changes only the agent's stopping behavior. It does not change tool
permissions, the scene, or plan review: any approval the turn would normally
ask for still applies.

## Shape

- **State** — `crates/core/src/goal.rs`. `GoalBoard` holds a conversation's
  goals, oldest first, with at most one `Active`; the others are `Completed`
  (with the evidence summary) or `Cancelled` (replaced by a newer `/goal`, or
  abandoned). `SharedGoal` is the `Arc<Mutex<..>>` the core run loop and the
  `goal` tool share; `CoreCtx::goal` owns it. The board lives in memory only —
  a conversation loaded from storage starts with no goals (the `/goal` prompt
  stays in its transcript like any other user message).
- **Command** — `Command::SetGoal { objective }`. `/goal` records the goal and
  broadcasts `Event::GoalChanged` *before* the turn starts, so the goal-mode
  preamble and the `goal` tool are on the turn's very first request. The turn's
  prompt is the command as typed (`/goal <objective>`), so the transcript and
  the model both see that the request is a goal. Starting a new goal cancels
  the active one. While a turn is in flight the goal prompt is steered; the
  goal itself is already active.
- **Prompt** — `GOAL_NOTE` in `core_task/prompts.rs` is appended to the system
  preamble on every turn with an active goal: the user will not prompt again,
  a stop hook blocks premature stops, completion is evidenced deliverable by
  deliverable, and the `goal` tool closes it.
- **Tool** — `crates/core/src/tools/goal.rs`, offered only while a goal is
  active and bound to the goal id the turn's roster was built under (a turn
  whose goal was replaced mid-flight cannot close the replacement). Ops:
  `status`, `complete { summary }` (the evidence), `cancel { summary }` (the
  reason). Closing broadcasts `GoalChanged`.
- **Stop hook** — `CoreCtx::goal_stop_hook`, called by the run loop when a turn
  ends with `StreamOutcome::Finished` and nothing is steered. If a goal is still
  active it bumps the continuation count, broadcasts `GoalChanged`, and starts
  a new turn whose prompt is `goal::stop_hook_reminder` (time elapsed,
  continuation count, original objective, and the instruction to audit every
  deliverable against concrete evidence). There is no iteration cap: the goal
  ends only when the agent closes it through the tool, a new `/goal` replaces
  it, or the user interrupts it. A turn cut by the user (`Cancelled`) or by a
  steered prompt (`Preempted`) does not continue — the user is driving.

## UI

- `Event::GoalChanged` carries the whole board; the tab's `SessionScreen` keeps
  it (`SessionMessage::SetGoals`) and forwards it to the sidebar.
- **Active Goal indicator** — one row directly above the composer while a goal
  is active: `◆ Active Goal #N — <objective> · ×<continuations>`.
- **Sidebar** — a `Goals` section (hidden when there are none) listing every
  goal with its status, objective, continuation count while active, and the
  recorded summary.
- **Bare `/goal`** — opens the read-only Goals dialog on the board the core
  last reported: the active goal is selected, and every earlier goal follows
  with its status, objective, continuation count/elapsed time while active, and
  the summary it closed with (`↑↓`/`j`/`k` walk, `Esc`/`q` close). With no
  goals it says so. Like the `/todo` popup it snapshots at open, so `/goal`
  again refreshes it.
- A session reset, a loaded session, and a fork clear the board (the fork
  rewinds the conversation the goal described).
- The headless `run` mode does not expose `/goal`.
