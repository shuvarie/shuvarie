# Compaction: from splice-and-summarize to budgeted checkpoints

> File references in this document are module-level. Line numbers drift
> and were dropped; grep the module for the symbol named beside them.

Today our compaction is one operation: walk back from the newest message until
`keep_recent_tokens` is met, floor the tail at four messages, serialize the head,
have a model summarize it, then **rewrite the message tree** — append a
`summary`-flagged row, reparent the first tail message under it, and reset the
active leaf to the old tip. The summary is lossy, irreversible, and sized from a
constant that is wrong for most models.

Crush's `internal/compaction` solves the same problem with seven decisions we do
not make. This document adopts them, in an order where each phase ships on its
own and can be reverted on its own.

## Where we are

| # | Behaviour | Evidence | Consequence |
| --- | --- | --- | --- |
| 1 | Tail is a flat `keep_recent_tokens` (default 20 000) | `crates/config/src/`, `crates/core/src/compaction.rs` | 3 % of a 600 k window, 44 % of a 65 k one. A rounding error on large models, most of the budget on small ones |
| 2 | No ceiling on the kept tail, no share invariant | `compaction.rs` | A small-history overflow keeps 4 messages and summarizes 3: the checkpoint replaces less than it keeps |
| 3 | Cut is chosen by token walk + message-count floor, not by turns | `compaction.rs`, `MIN_TAIL_MESSAGES = 4` | The kept tail routinely starts mid-turn: the model resumes on an assistant reply whose user request is already summarized |
| 4 | Summarizer request is unbudgeted | `compaction.rs` (`context_budget: None`, no `max_turns`/token cap) | A summarizer on a nearly-full session is rejected for being too long — the failure compaction exists to prevent |
| 5 | Region is sent whole | `core_task/` | Providers that truncate rather than reject silently write a checkpoint that never saw most of what it replaced |
| 6 | Compaction rewrites the tree | `core_task/` | No undo, no preview, no way back to the exact text; the only recovery is navigating a branch, and the model gets no pointer |
| 7 | Summary carries no machine-readable provenance | `append_summary` (`crates/db/src/store/`) | Counts and "what was replaced" exist only as prose the next summarizer re-summarizes |
| 8 | Stale tool output is only capped, never pruned | `crates/llm/src/context_policy.rs`, `tool_output_max_chars: 16_000` | Every result is truncated to 16 k chars forever; nothing reclaims the ones that stopped mattering |
| 9 | Token measure is `chars/4` over text plus tool records | `crates/llm/src/context_policy.rs`, `compaction.rs` | No framing cost per call/result, no image cost, no measured system-prompt/tool overhead |
| 10 | `riglite`'s `TrimPlan` silently drops the oldest messages when stubbing is not enough | `vendor/riglite/src/context/trim.rs` | A second, unreported rewrite path that the tree does not record and no event surfaces — **fixed in P5**: `Budget::allow_drop(false)` stops the run instead |

What already works and should not be touched: measured trigger from
`last_usage` (`core_task/`), the reactive overflow path with
`MAX_OVERFLOW_RETRIES` and turn replay (`core_task/`, `4499-4560`), the
`<read-files>`/`<modified-files>` ground truth derived from tool records
(`compaction.rs`), and `/compact <instruction>` focus (`compaction.rs`).

## The seven rules

**R1 — Size everything from the usable window, not from constants.**
`usable = max(window − overhead, window / 2)`; `overhead` is *measured* as
`reported_prompt_tokens − estimated_messages`, capped at 50 % of the window and
ignored when either side is unknown. Tail = 15 % of usable (floor 4 096); a
configured tail is an override capped at 25 %. Reserve = 20 % of the window, or
20 k above 200 k, extended to the pending `max_tokens` capped at 25 %.

**R2 — The summarizer call is a request like any other.**
`max_tokens` clamped to `[1 024, 8 192] ∩ (window − prompt)`, with a `tight`
flag logged when even the floor does not fit. The region handed to it is capped
at 60 % of usable; beyond that, summarize the *pruned* view instead of a region
the provider would truncate.

**R3 — The cut respects turns, a ceiling, and a share.**
Prefer a user-turn boundary; widen backwards for `min_tail_turns = 2` only while
under the ceiling (`2 × tail`); never let the tail exceed 50 % of the transcript
being compacted; when one oversized turn blows the ceiling, cut inside it at a
safe boundary and record that (`split_turn`), reporting `over_ceiling` when even
that fails.

**R4 — The checkpoint carries provenance the model never writes.**
A generated footer — replaced/kept counts, token estimates, the spill path —
appended after generation, stripped before a later merge, and re-parsed for
display. The model is told to point at the file, not to quote it.

**R5 — Compaction is a projection over history, not a rewrite of it.**
The session stores `summary_id` + `summary_cut_id`; the send view is rebuilt as
`[checkpoint] + rows[cut..]`. The tree is left alone, so undo is a pointer write,
preview is a row that may be deleted, and a dangling pointer falls back to the
full transcript rather than a fragment.

**R6 — Prune stale tool output before compacting.** A view-only pass that
replaces old tool-result bodies with a one-line skeleton (call kept, so the model
can re-run it), protecting the last two turns, a token window, and tools whose
output cannot be re-derived. Storage untouched. Advance in fixed-size batches so
the sent prefix stays byte-identical and the prompt cache survives.

**R7 — The deterministic part of the checkpoint is not model prose.**
Crush builds a memory ledger with a small model per turn. We already hold the
data it reconstructs: `tool_records` carry file changes, commands, exit status,
and durations. Render an appendix from those — files modified, commands run and
how they ended, open todos — and let the model narrate only what the records
cannot say.

## Riglite already had most of this

`vendor/riglite/src/memory/compaction.rs` is 1 590 lines of compaction machinery
that nothing in `crates/` imports — `grep CompactionPolicy` over our crates
returns no matches. It already provides:

| What | Where | Gap against Crush |
| --- | --- | --- |
| `cut_at` — token walk that never splits a call from its result | `compaction.rs` | No turn boundary, ceiling, share, or split-turn reporting |
| `keep_recent` = `min(20 000, input_limit / 4)` | `compaction.rs` | A flat floor, not a share of the window |
| `Summarizer::request` — region sizing, `AFTER_OVERFLOW`, snippets | `compaction.rs` | `summary_tokens: 32 000` is 4× the useful cap; reserve is a constant |
| `ClearToolOutputs` — placeholder for stale tool output | `compaction.rs` | No protected turns/tools, no batching, drops error text |
| `SummaryState` + `TrackArgument` — tracked tool arguments carried across compactions | `compaction.rs` | — |
| `apply_summary` / `undo_summary` / `Compacted` | `compaction.rs` | Coupled to `Conversation`'s log, not our message tree |

So P0 and P2 below belong **in the fork**, not in a new `crates/llm` module, and
P5 and the tracked-file lists of P3 should reuse what is there rather than
re-derive it. Our `<read-files>`/`<modified-files>` lists are `TrackArgument`
reimplemented.

## Phases

Each phase is independently shippable and revertable. P0–P3 need no schema
change.

### P0 — One shared budget module — **done in the fork**

`vendor/riglite/src/memory/compaction/budget.rs`, re-exported from
`riglite::memory`: Crush's `compaction.go` arithmetic, in integers rather than
floats.

- `overhead(reported, estimated_messages, window) -> u64`
- `usable_window(window, overhead) -> u64`
- `tail_budget(window, configured) -> u64` and `tail_ceiling(tail) -> u64`
- `reserve(window, max_output_tokens) -> u64`
- `should_compact(used, window, max_output_tokens) -> bool`
- `checkpoint_output_budget(window, prompt, model_default) -> (u64, bool)`
- `region_limit(window) -> u64`
- `ModelSpec::request_window()` — the input limit when the provider caps it
  below the window, which is what a request may actually send

Twelve tests port Crush's numeric cases (`TestTailBudget`, `TestOverhead`,
`TestUsableWindow`, `TestReserve`, `TestShouldCompact`,
`TestCheckpointOutputBudget`) across 65 536, 128 000, 200 000, 600 000 and an
unknown window.

Still to do in shuvarie: re-export from `crates/llm` and use it — see P1.

### P1 — Wire the trigger and the summarizer budget — **done**

- `CompactionHook` takes the model's **window** and the reserve, and its stop
  test is `window - used <= reserve` (`crates/llm/src/context_policy.rs`). A
  configured reserve replaces the derived one; `with_max_output_tokens` lets a
  caller fold the pending completion in (`should_compact(window, max_out)`),
  and an unknown window never stops. The old test subtracted the preamble as
  well as the reserve, double-counting a system prompt the measured usage
  already includes; that is gone.
- `context_budget()` (`core_task/`) sizes `reserved` from `reserve(window, 0)`
  unless configured, and the tail from `tail_budget(window, configured)` — never
  a bare `0` into `Budget::tail`, which means "keep nothing" there.
- `compaction::summarize` takes `CompactionLimits { keep_recent_tokens, window }`:
  the region is cut to `region_limit(window)` keeping its newest part, and the
  request asks for `checkpoint_output_budget(window, prompt, 0)` tokens through
  the new `WorkerRequest::max_tokens`.
- Config: `reserved` and `keep-recent-tokens` default to `0` = size from the
  window; `ContextConfig::usable` is gone, because under auto sizing it would
  have returned the whole window.

Tests: the reserve follows the window; a configured reserve replaces it; an
unknown window never triggers; a pending completion moves the trigger; the
summarizer budget follows the window and is floored when tight; an oversized
region keeps its newest part and an unknown window caps nothing.

### P2 — The planner — **in the fork and wired**

`vendor/riglite/src/memory/compaction/plan.rs`: `plan_cut(messages, from, policy,
counter) -> Option<WindowCut>`, with `CutPolicy` (`new`, `from_spec`,
`min_tail_turns`, `max_tail_tokens`, `ceiling`) and `WindowCut` (`index`,
`summarized`, `kept`, `kept_tokens`, `split_turn`, `ceiling`, `over_ceiling`).

- one prefix-sum pass, not a per-candidate walk;
- snap forward to a user-message boundary, widen backwards for `min_tail_turns`
  under the ceiling;
- ceiling = `min(2 × tail, 50 % of the span)`, enforced as a post-condition:
  if the snapped cut keeps more, cut forward to the next boundary under it;
- `split_turn` when that boundary is not a user message; `over_ceiling` when no
  boundary fits.

**Adapted from Crush: `safeCuts`.** Theirs tracks pending tool-call ids because
a call and its result are separate messages. In riglite they are separate too,
so the pending-set walk is ported — but `starts_turn` had to be narrowed: this
format answers a reply's calls in user messages of their own, so a bare
`Message::User` test would make every tool exchange a turn boundary and the turn
floor meaninglessly easy to meet.

**Wired into shuvarie.** `crates/core/src/compaction.rs::select_plan` now states
the same four rules over our own span model, not by converting stored rows into
`Arc<Message>`:

| Rule | Why |
| --- | --- |
| The tail ends at a user row | so the model resumes on a request, not on a reply whose question was summarized away |
| `MIN_TAIL_TURNS` widened back under the ceiling | one agentic turn can run to a hundred tool calls |
| ceiling = `min(2 × budget, ½ the span)` | a compaction must replace at least what it keeps |
| `tighten` forward, reporting `split_turn` / `over_ceiling` | an unaffordable tail shrinks or says so |

`CompactionPlan` grew `summarized`, `kept`, `kept_tokens`, `split_turn`,
`ceiling` and `over_ceiling()`. Nothing needs a schema change.

**Not ported: `safeCuts`.** In our schema tool calls and results are not rows —
they live in `tool_records` and are replayed inside the assistant row that made
them — so every row boundary is already a safe cut. The module documents this so
nobody adds the pending-call set later.

**Two findings while wiring it.**

1. The share rule is degenerate on a span *smaller* than the budget: half of a
   one-token transcript is zero, so the post-condition demanded a cut so late
   that the tail kept a single message. The ceiling now skips the share below the
   budget, where the small-history floor decides instead.
2. A head holding nothing but the previous summary now returns `None` rather
   than a plan: folding a summary into itself rewrites it once per overflow and
   frees nothing.

Tests: the cut snaps forward past a reply to the next turn; the floor widens to
two turns when the ceiling affords it; `summarized >= kept` on a 4 000-token span
with a 1 000-token tail; an oversized turn is split rather than swallowed; a
single oversized reply reports `over_ceiling`; a head of only the previous
summary reports nothing to compact.

### P3 — Checkpoint artifact — **done**

- **Footer.** `compaction::Info { replaced_messages, replaced_tokens, kept_messages,
  kept_tokens, transcript }` renders `<compaction_info …>` with the counts as
  attributes, which a program reads, and again as sentences, which the model
  reads. It is appended after generation so it can never interleave with
  streaming deltas, and `body()` strips it before a later compaction folds the
  summary in — otherwise the merge re-summarizes counts that describe the
  previous generation.
- **Spill.** `compaction::transcript` writes the displaced region under
  `data_dir()/compaction/<session>/<ts>-<seq>.txt`: 4 MB cap keeping the newest
  part, the newest 5 regions kept, one path component per session id so an id
  cannot traverse, and best-effort throughout — a region that cannot be written
  leaves the footer without a path rather than failing the compaction.
- **Prompt.** The previous checkpoint is passed as its own `<previous_checkpoint>`
  section with “carry forward everything in it that still matters … do not
  compress it into a shorter restatement”, instead of appearing as just another
  `### Assistant (prior summary)` transcript block. The format gained
  `## Decisions and Rejections` (a decision with why, an approach with why it was
  dropped), a quoted-constraints rule, and an exact-identifier rule; the spill
  path is named so the model looks a quote up rather than guessing at it.
- **`over_ceiling` surfaced.** A tail that could not be shrunk under its ceiling
  emits `Event::CompactionNotice`, shown as the session status line and printed
  by the headless runner. Without it a checkpoint that honored no budget looked
  clean, and the next turn simply compacted again.

Tests: the footer names the region and the file; it is stripped before a merge
and an unterminated one is left alone; a region is written where the footer can
name it; an oversized region keeps its newest part; a session keeps only its
newest five; a session id cannot escape the data directory; a missing data
directory yields no pointer; and the manual-compaction test now asserts the row
carries prose *plus* a footer whose body is what a later merge reads.

### P4 — Compaction becomes a projection — **done**

The structural change: a compaction no longer rewrites the transcript.

- **Schema.** Migration `20261215_090000_session_compaction_pointers.sql` adds
  `summary_id`, `summary_cut_id`, `prev_summary_id`, `prev_cut_id` to `sessions`
  — additive and nullable. The snapshot beside it was written by hand (no
  `toasty` CLI in this environment); it has since been regenerated with the
  standalone CLI (`toasty -p shuvarie-db migrate snapshot`) under Toasty 0.12,
  which only changed the recorded storage width of auto-increment keys — the
  same `INTEGER PRIMARY KEY AUTOINCREMENT` the earlier snapshots produce, so no
  migration was needed.
- **Rows.** `Store::append_checkpoint` writes the summary as a **root of its
  own** and leaves the leaf alone, where `append_summary` reparented the tail and
  moved the tip. `Store::set_checkpoint` writes the pointers.
- **View.** `Session::checkpoint` holds the row, and `history_for_send_until`
  returns `[checkpoint] + rows[cut..]`. Nothing reparents, the leaf never moves,
  and the active path keeps every message, so the whole history stays navigable
  while it is compacted.
- **Undo.** `/uncompact` (`Command::RestoreCompaction`) restores
  `prev_summary_id`/`prev_cut_id` and deletes the row it discarded; on the first
  compaction it drops back to the full transcript. That is the payoff for not
  rewriting anything: undoing a lossy rewrite is a pointer write.
- **Fork.** A fork keeps the checkpoint only while its cut is still on the new
  path; a fork that rewinds past the cut drops it and sends what the path holds.
- **Dangling safety.** A cut that is no longer on the path (a deleted row) drops
  the checkpoint, so the session sends its whole transcript rather than a gap.
- **Usage anchoring.** The cut counts as where the current conversation starts,
  so pre-compaction requests no longer seed the measured trigger against a
  history that just shrank.
- **`/tree`.** A checkpoint is off the tree, so `from_stored` filters summary rows
  that are not on the path out of the nodes list.

Tests: the view is the checkpoint plus the kept tail while the transcript stays
whole; a dangling cut sends everything; a checkpoint stays out of the tree; undo
steps back a generation and then to the full transcript; the integration tests
for manual compaction and for a restart on a compacted session now assert the
pointers and the projected view instead of a splice.

### P5 — Prune pass — **done**

Extends riglite's `ClearToolOutputs` rather than adding a second pass, and is
called from shuvarie's request path (`crates/llm/src/prune.rs`):

- **A skeleton, not a placeholder.** `[output cleared: `read_file` returned about
  12000 tokens, 340 lines; run it again if you need the output.]` names what ran
  and how much went, so the next model can tell a cleared read from a cleared
  test run. The call stays. `is_cleared` matches the marker as a prefix, so
  clearing stays idempotent.
- **Policy.** `ClearToolOutputs::for_window(window)` sizes every share from the
  window: nothing is cleared until the transcript is 60 % of what a request may
  read, the last two turns stay whole, `question` and `todo` are never cleared (an
  answer the user gave and the task list cannot be re-derived), and the newest
  quarter of the window is kept regardless. An error result is never cleared —
  its one line is what tells the next model not to repeat the attempt.
- **Batching.** The reclaim advances in `minimum_reclaim`-sized batches, so an
  intermediate turn sends a byte-identical prefix and the provider's prompt cache
  survives; a test pins that the prefix does not move until a whole batch is
  crossed.
- **A view decision.** Storage, the pane and a later compaction keep the full
  text; only the request is smaller. Config: `context prune-tool-results`
  (default `true`).

**Item 10, settled.** Shuvarie's budget now sets `Budget::allow_drop(false)`, so
`TrimPlan` stubs old tool results and nothing else: when that is not enough,
`ContextHook` stops the run instead of silently sending less than the
conversation holds. A fragment the host never chose was the one rewrite an
in-process caller could not see; now the caller is told and compacts.

Tests: stale output becomes a skeleton naming the call while the newest turn is
untouched; a short session is left alone; an old `read_file` is cleared beside a
`question` answer of the same size and age that is not. In the fork: the
protection window, protected tools, the start threshold, batching, the skeleton
form, and `Budget::allow_drop(false)` leaving the history standing.

### P6 — Deterministic appendix — **done**

The part of a checkpoint no model writes: `compaction::appendix(records)` renders
what the span actually did, from records the session already stores, and costs no
call.

- **Files changed** — one line per path with the last thing that happened to it
  (`edited`, `written`, `deleted`, `added`/`updated` from a patch, `moved to`), in
  first-touched order. A path edited and then deleted appears once, as deleted.
- **Commands run** — distinct `run_shell` commands with how their last run ended,
  failures first: a command that did not work is what tells a successor not to
  repeat the attempt, and it is the fact prose most often drops. Capped at ten.
- **Open todos** — replayed from the span's own `todo` calls via
  `replay_board`, chapter by chapter, finished items omitted.

The block is attached to every checkpoint verbatim, after the prose and before
the footer. It is regenerated from the records the checkpoint *stands in for*
(`message_seq < cut`), so a merge supersedes the previous record rather than
carrying two, and `body()` strips both generated blocks before a summary is
folded in.

This is Crush's ledger claim without its cost: they run a small model per turn to
distill observations, and their memory flag defaults to off. Files, commands and
tasks are already facts we hold, so recording them needs no model and cannot
drift.

Tests: the appendix names files, commands and open todos with failures first; a
path keeps only its newest change; nothing to record renders nothing; and a merge
strips the appendix as well as the footer.

## Config surface

| Key | Today | After | Notes |
| --- | --- | --- | --- |
| `context.keep-recent-tokens` | 20 000, absolute | `0` = auto (15 % of the window, floor 4 096, cap 25 %); set = override | saved configs keep their explicit value |
| `context.reserved` | 20 000, subtracted | `0` = auto (`reserve()`); set = replaces | |
| `context.prune-tool-results` | — | `true` | new |
| `context.transcript-dir` | — | the platform data directory | new; where a checkpoint's displaced transcript is kept. Set so the spill can live on another volume, and so a test that compacts does not write into a real user's data directory |
| `context.tool-output-max-chars` | 16 000 | unchanged | becomes the hard per-result ceiling; pruning is the graduated layer |

## What we deliberately do not copy

- **`safeCuts`** — our tool activity is row-atomic (P2).
- **Preview across a wire** — their `Preview` travels proto → server → backend →
  coordinator → workspace → client only because the TUI is a separate process.
  Ours is in-process: staging `/compact` for confirmation is an event and a
  modal, not a protocol. Deferred; the pointer work in P4 makes it cheap later.
- **A per-turn memory ledger** — one small-model call per turn is a real cost,
  and P6 gets most of the benefit from data we already store.
- **Their `chars/4` estimator** — inherited only because we have nothing better
  today. If a provider exposes a token-count endpoint, prefer it.

## Where this leaves us

All six phases have landed. Compaction now: sizes itself from the model's window
(P0), triggers on a measured reserve and budgets its own summarizer request (P1),
cuts on turn boundaries under a ceiling (P2), writes a checkpoint with a generated
footer and a spilled transcript (P3), **projects** over a transcript it never
rewrites, so undo is a pointer write (P4), prunes stale tool output from the
request before compacting (P5), and attaches a deterministic record of what the
span did (P6).

Settled along the way:

- **Tests no longer write into the data directory.** The spill root comes from
  `context.transcript-dir`, and every test config points it at its own scratch
  directory (`empty_config` in `crates/core/tests/core_task/`); the integration
  test asserts the region landed there.
- **A repeated compaction resumes from the previous checkpoint.** The resume point
  is passed into `select_plan` rather than inferred from a `summary` row, because a
  checkpoint is off the message tree and there is no row to find. Without this the
  second compaction re-summarized the whole session and dropped the first one's
  distilled memory.
- **Usage anchoring keys on the checkpoint's `seq`**, not on a dense index: rows
the checkpoint keeps verbatim were written before it, so their stored usage was
  measured against the history it replaced and must not seed the trigger.

Still open:

1. **Checkpoint role.** Crush sends its checkpoint as a **user** turn; we send an
   **assistant** row. Changing it touches `history_for_send_until` and the
   role-adjacency case a `split_turn` cut creates (an assistant checkpoint followed
   by an assistant reply), and needs its own provider-compatibility evidence.
2. **Spill retention** — per-session under the data directory, 5 regions × 4 MB.
   Confirm that is acceptable disk use, or drop to 3.
3. **Does `/compact` need a preview modal**, or is fire-and-forget with the footer
   enough?
4. **Fork-with-summary still splices the tree**, deliberately: a fork genuinely is
   a new branch and its prefix summary hangs from the fork point. The two
   mechanisms cannot be confused because a checkpoint is never on a chain.

Deferred review nits, recorded so they are not rediscovered: `fork_session` carries
`#[allow(clippy::too_many_arguments)]` where a `ForkOptions` struct would read
better; `append_summary`/`append_checkpoint` are near-duplicates; the appendix's
`Vec::iter_mut().find()` is O(n²) at trivial sizes; and `prune::tool_outputs`
clones the history into `Arc`s per request because `ClearToolOutputs::clear` takes
`&mut [Arc<Message>]`, where a `&mut [Message]` entry point in the fork would avoid
two full copies per turn.
