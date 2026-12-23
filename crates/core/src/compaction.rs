//! LLM-driven compaction: when the context budget is exceeded, summarize the
//! older portion of the conversation into a compact Markdown summary so the
//! session can continue without re-sending the full history on every turn.
//!
//! Modeled on OpenCode/Pi-style compaction: keep a token-budgeted verbatim
//! "tail" of recent messages (`keep_recent_tokens` from `[context]`, sized from
//! the model's window, floored at a minimum message count only when the budget
//! keeps nothing), summarize everything before it, and on repeated compactions
//! resume the summarized span from the previous summary message — folding it in
//! as prior context instead of summarizing a summary-of-a-summary. The
//! serialized transcript includes tool activity (name, args, truncated output)
//! and ends with ground-truth
//! `<read-files>`/`<modified-files>` lists derived from the tool records of
//! the span. The summary is persisted as a `summary`-flagged assistant
//! message; subsequent turns send `[summary, tail]` instead of the full
//! history.
//!
//! Both sizes follow the window rather than a constant ([`CompactionLimits`]):
//! a fixed twenty thousand tokens is most of a sixty-five-thousand-token window
//! and a rounding error on a six-hundred-thousand-token one, and a summarizer
//! that asks for more than the window has left is rejected for being too long,
//! which is the failure compaction exists to prevent.

use shuvarie_db::{MsgRole, StoredMessage};
use shuvarie_llm::FileChange;
use shuvarie_llm::ProviderClient;
use shuvarie_llm::file_change::PatchFileKind;

use std::path::Path;

use crate::tool_record::ToolRecord;

mod transcript;

pub use transcript::write_in as write_transcript_in;

/// Remove a spilled region: a checkpoint that could not be written names none, so
/// its file would be garbage nothing points at.
pub fn remove_transcript(path: &Path) {
    transcript::remove(path);
}

/// The most characters of one message body a summary request carries. The spill
/// keeps the whole text ([`serialize_head_full`]); this bounds only what the
/// summarizer is shown, because that request has to fit a window.
const BODY_MAX_CHARS: usize = 2_000;
const TOOL_ARGS_MAX_CHARS: usize = 500;
const MIN_TAIL_MESSAGES: usize = 4;
/// Recent user turns kept when they fit under the ceiling. A preference, bounded
/// by [`ceiling_for`]: one agentic turn can run to a hundred tool calls, and an
/// unconditional floor lets it swallow the whole tail budget.
const MIN_TAIL_TURNS: usize = 2;
/// The chars/4 heuristic both this crate and rig count tokens with.
const CHARS_PER_TOKEN: usize = 4;

/// The `[context]` settings one compaction runs under, resolved from the active
/// model's window.
///
/// Both sizes follow the window rather than a constant: a tail of twenty
/// thousand tokens is most of a sixty-five-thousand-token window and a rounding
/// error on a six-hundred-thousand-token one, and a summarizer that asks for
/// more than the window has left is rejected for being too long — the exact
/// failure compaction exists to prevent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionLimits {
    /// Tokens of the most recent conversation kept verbatim.
    pub keep_recent_tokens: u64,
    /// The model's request window in tokens; `0` when the catalog does not know
    /// it.
    pub window: u64,
}

impl CompactionLimits {
    /// The largest transcript one summarizer request may read; `0` when the
    /// window is unknown and nothing can be said.
    pub fn region_limit(&self) -> u64 {
        shuvarie_llm::region_limit(self.window)
    }

    /// The `max_tokens` to ask a summarizer for when its request is
    /// `prompt_tokens` long, and whether the window could not afford the floor.
    ///
    /// The model's own default is not known here, so the window alone bounds the
    /// budget. `tight` is reported rather than acted on: such a request is still
    /// sent, because a summary of a nearly full session is worth more than
    /// none.
    pub fn checkpoint_tokens(&self, prompt_tokens: u64) -> (u64, bool) {
        shuvarie_llm::checkpoint_output_budget(self.window, prompt_tokens, 0)
    }
}

/// How one compaction pass is sized, and where it keeps the text it replaces.
///
/// The two travel together because every caller that compacts needs both, and a
/// spill directory has to be choosable per run rather than read from the
/// process environment: a test that compacts must not write into the user's data
/// directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionSettings {
    /// The `[context]` limits resolved for the active model.
    pub limits: CompactionLimits,
    /// Where a checkpoint's displaced transcript is kept; `None` disables the
    /// spill, and the checkpoint then carries no pointer.
    pub transcripts: Option<std::path::PathBuf>,
}

impl CompactionSettings {
    /// Settings for `limits` that spill under the platform data directory.
    pub fn data_dir(limits: CompactionLimits) -> Self {
        Self {
            limits,
            transcripts: shuvarie_config::data_dir().ok(),
        }
    }

    /// These settings spilling under `dir` instead, which is what a test drives.
    #[must_use = "the setting applies to the returned value"]
    pub fn with_transcripts(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.transcripts = dir;
        self
    }
}

const SUMMARY_PREAMBLE: &str = "\
You are a conversation summarizer for an agentic coding assistant. \
You will be given a transcript of an earlier conversation (user messages, \
assistant replies, and tool activity) that no longer fits in the model's \
context window. Produce a concise structured summary so the assistant can \
continue working without the full history. Use this format:\n\n\
## Objective\nWhat the user asked for and the current goal.\n\n\
## Important Details\nKey facts, constraints, and context discovered. Quote a constraint \
the user stated rather than paraphrasing it.\n\n\
## Work State\nWhat has been done so far, files changed, commands run, and their results. \
Move finished work out of what remains.\n\n\
## Decisions and Rejections\nEach decision that still governs the work, with why it was made, and each \
approach that was tried and dropped, with why it was dropped. A successor that \
reopens a rejected approach is the failure this summary exists to prevent.\n\n\
## Next Move\nWhat remains to be done and the immediate next step, specifically enough to \
act on.\n\n\
## Relevant Files\nPaths of files that were read or modified, with a one-line note each.\n\n\
The transcript may include tool-activity lines ([tool (worker) status] followed \
by truncated output) and may end with <read-files> and <modified-files> \
sections listing the files actually read or modified in the span — ground \
the Relevant Files section in those lists.\n\n\
Keep exact identifiers: file paths, symbol and function names, commands, error \
strings, and configuration keys, copied character for character. Never guess \
that a step succeeded, and never soften an uncertainty to sound finished — \
\"unclear whether that was verified\" beats a confident wrong answer.\n\n\
Keep the summary concise and information-dense. Do not include full file \
contents or tool outputs — reference them by path and line where relevant.";

/// The machine-written footer a checkpoint carries: what it replaced, what it
/// kept, and where the displaced text went.
///
/// Counts and the path are generated rather than model-written, so a reader —
/// and the model itself — can trust them. [`body`] strips the footer before a
/// later compaction folds the summary in, so bookkeeping is never re-summarized.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Info {
    /// Messages the checkpoint stands in for.
    pub replaced_messages: usize,
    /// Their estimated size.
    pub replaced_tokens: u64,
    /// Messages still following verbatim.
    pub kept_messages: usize,
    /// Their estimated size.
    pub kept_tokens: u64,
    /// Where the replaced text was kept, when it could be.
    pub transcript: Option<std::path::PathBuf>,
}

/// What a checkpoint's footer opens with.
const INFO_OPEN: &str = "<compaction_info";
/// What it closes with.
const INFO_CLOSE: &str = "</compaction_info>";

/// What the generated record of the span opens with.
pub const RECORDS_OPEN: &str = "<session_records>";
/// What it closes with.
pub const RECORDS_CLOSE: &str = "</session_records>";

/// How many distinct commands the appendix names. A session runs the same build
/// dozens of times; the durable lesson is which commands exist and how the last
/// one ended, not every attempt.
const MAX_COMMANDS: usize = 10;

impl Info {
    /// The footer, without any surrounding model output.
    ///
    /// The counts appear twice on purpose: as attributes, which a program
    /// reads, and as sentences, which the model reads. Neither has to infer from
    /// the other.
    pub fn render(&self) -> String {
        let mut open = format!(
            "{INFO_OPEN} replaced_messages=\"{}\" replaced_tokens=\"{}\" kept_messages=\"{}\" \
             kept_tokens=\"{}\"",
            self.replaced_messages, self.replaced_tokens, self.kept_messages, self.kept_tokens
        );
        let mut lines = vec![format!(
            "This checkpoint replaces {} earlier messages (~{} tokens).",
            self.replaced_messages, self.replaced_tokens
        )];
        if let Some(path) = &self.transcript {
            open.push_str(&format!(" transcript_path=\"{}\"", shown(path)));
        }
        if self.kept_messages > 0 {
            lines.push(format!(
                "The {} most recent messages (~{} tokens) were not summarized and follow verbatim.",
                self.kept_messages, self.kept_tokens
            ));
        }
        if let Some(path) = &self.transcript {
            lines.push(format!("Full text of the replaced region: {}", shown(path)));
            lines.push(
                "When you need an exact quote, error message, or file body from before this \
                 checkpoint, read that file instead of guessing at it."
                    .to_string(),
            );
        }
        format!("{open}>\n{}\n{INFO_CLOSE}", lines.join("\n"))
    }
}

/// `path` as the footer shows it.
///
/// The path comes from `context.transcript-dir`, which the user controls. A quote
/// or an angle bracket in it would break the `<compaction_info>` block that
/// [`body`] later searches, and a control character would break it invisibly, so
/// both are replaced rather than emitted. The prose line shows the same text as
/// the attribute, so a reader and a parser never disagree.
fn shown(path: &std::path::Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| match c {
            '"' | '<' | '>' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

/// `summary` without the footer [`Info::render`] wrote.
///
/// A later compaction merges the earlier summary as prior context; leaving the
/// footer in would have it re-summarize counts and a path that describe the
/// previous generation rather than the current one.
pub fn body(summary: &str) -> &str {
    let end = generated(summary, INFO_OPEN, INFO_CLOSE)
        .into_iter()
        .chain(generated(summary, RECORDS_OPEN, RECORDS_CLOSE))
        .min()
        .unwrap_or(summary.len());
    summary.get(..end).unwrap_or_default().trim_end()
}

/// Where the block `open`…`close` begins, when `summary` holds it whole.
///
/// An unterminated block is left alone: a model that echoed an opening tag would
/// otherwise have everything after it thrown away.
fn generated(summary: &str, open: &str, close: &str) -> Option<usize> {
    let start = summary.find(open)?;
    summary
        .get(start..)
        .and_then(|rest| rest.find(close))
        .map(|_| start)
}

/// `text` with its footer stripped as an owned string, for a caller that needs
/// to keep it past the summary it came from.
pub fn body_owned(text: &str) -> String {
    body(text).to_string()
}

/// The part of a checkpoint no model writes: what the span actually did.
///
/// A summary is prose about the work, and prose loses the things a successor
/// trips over — which files were touched, how the commands it ran ended, which
/// tasks are still open. Those are already in the session's tool records; this
/// renders them rather than asking a model to reconstruct them, and it costs no
/// call. The block is attached to every checkpoint verbatim and is regenerated
/// from the records the checkpoint stands in for, so it stays a record of what
/// happened rather than a summary of a summary.
///
/// `None` when the span changed no file, ran no command and left no task open.
pub fn appendix(records: &[ToolRecord]) -> Option<String> {
    let mut sections: Vec<String> = Vec::new();
    let files = changed_files(records);
    if !files.is_empty() {
        let mut out = String::from("Files changed:\n");
        for (path, kind) in &files {
            out.push_str(&format!("- {path} ({kind})\n"));
        }
        sections.push(out.trim_end().to_string());
    }
    let commands = commands(records);
    if !commands.is_empty() {
        let mut out = String::from("Commands run:\n");
        for (command, status) in &commands {
            out.push_str(&format!("- {command} ({status})\n"));
        }
        sections.push(out.trim_end().to_string());
    }
    if let Some(todos) = open_todos(records) {
        sections.push(todos);
    }
    if sections.is_empty() {
        return None;
    }
    Some(format!(
        "{RECORDS_OPEN}\nThis block is generated from the span's tool calls, not written by a \
         model: it is what happened, not a description of it.\n\n{}\n{RECORDS_CLOSE}",
        sections.join("\n\n")
    ))
}

/// The files the span changed, with the last thing that happened to each, in the
/// order they were first touched.
///
/// A path that is edited and then deleted appears once, as deleted: the newest
/// fact about it is the one that holds.
fn changed_files(records: &[ToolRecord]) -> Vec<(String, &'static str)> {
    let mut files: Vec<(String, &'static str)> = Vec::new();
    for record in records {
        for (path, kind) in change_kinds(&record.file_change) {
            match files.iter_mut().find(|(seen, _)| *seen == path) {
                Some(slot) => slot.1 = kind,
                None => files.push((path, kind)),
            }
        }
    }
    files
}

/// The path-level facts of one file change.
fn change_kinds(change: &Option<FileChange>) -> Vec<(String, &'static str)> {
    match change {
        Some(FileChange::Edit { path, .. }) => vec![(path.clone(), "edited")],
        Some(FileChange::Write { path, .. }) => vec![(path.clone(), "written")],
        Some(FileChange::Delete { path, .. }) => vec![(path.clone(), "deleted")],
        Some(FileChange::Patch { files }) => files
            .iter()
            .flat_map(|file| {
                let kind = match file.kind {
                    PatchFileKind::Add => "added",
                    PatchFileKind::Update => "updated",
                    PatchFileKind::Delete => "deleted",
                };
                let mut out = vec![(file.path.clone(), kind)];
                if let Some(moved_to) = &file.moved_to {
                    out.push((moved_to.clone(), "moved to"));
                }
                out
            })
            .collect(),
        None => Vec::new(),
    }
}

/// The distinct commands the span ran, each with how its last run ended.
///
/// Failures come first: a command that did not work is what tells a successor not
/// to repeat the attempt, and it is the fact a prose summary most often drops.
fn commands(records: &[ToolRecord]) -> Vec<(String, &'static str)> {
    let mut seen: Vec<(String, &'static str)> = Vec::new();
    for record in records {
        if record.name != "run_shell" {
            continue;
        }
        let Some(command) = serde_json::from_str::<serde_json::Value>(&record.args_json)
            .ok()
            .and_then(|args| args.get("command")?.as_str().map(str::to_string))
        else {
            continue;
        };
        let status = match (record.ok, record.killed) {
            (_, true) => "cut off",
            (true, _) => "ok",
            (false, _) => "failed",
        };
        match seen.iter_mut().find(|(seen, _)| *seen == command) {
            Some(slot) => slot.1 = status,
            None => seen.push((command, status)),
        }
    }
    seen.sort_by_key(|(_, status)| *status == "ok");
    seen.truncate(MAX_COMMANDS);
    seen
}

/// The tasks the span left open, chapter by chapter.
///
/// The list is replayed from the span's own `todo` calls, so it is the state the
/// work was actually in when it was compacted. Finished items are left out: what
/// a successor needs is what is left to do.
fn open_todos(records: &[ToolRecord]) -> Option<String> {
    let board = crate::tools::todos::replay_board(records);
    let mut out = String::new();
    for chapter in board.chapters() {
        let open: Vec<&crate::tools::todos::TodoItem> = chapter
            .items
            .iter()
            .filter(|item| item.status != crate::tools::todos::TodoStatus::Done)
            .collect();
        if open.is_empty() {
            continue;
        }
        let title = match chapter.title.trim() {
            "" => format!("Open todos — chapter {}:", chapter.id),
            title => format!("Open todos — chapter {}: {title}:", chapter.id),
        };
        out.push_str(&title);
        out.push('\n');
        for item in open {
            out.push_str(&format!("- [{}] {}\n", item.status.as_str(), item.text));
        }
    }
    (!out.is_empty()).then(|| out.trim_end().to_string())
}

/// Everything a checkpoint request is built from beyond the transcript itself.
pub struct CheckpointContext<'a> {
    /// Sizes the request is budgeted against.
    pub limits: CompactionLimits,
    /// What a manual `/compact <instruction>` asked to foreground.
    pub instruction: Option<&'a str>,
    /// The previous checkpoint's prose, its footer already stripped: folded in
    /// as prior context so its coverage carries into this summary.
    pub previous: Option<&'a str>,
    /// Where the replaced text was kept, when it could be.
    pub transcript: Option<&'a Path>,
    /// Where to report that the window could not afford even the smallest
    /// checkpoint. A summarizer request whose prompt already exceeds the window
    /// is rejected however it is sent, so the caller is told rather than left to
    /// read the provider's refusal as a compaction failure.
    pub notices: Option<&'a tokio::sync::mpsc::Sender<crate::Event>>,
}

/// The summarizer's system preamble: the built-in summary format, plus the
/// user's focus instruction when one was given (`/compact <instruction>`) and the
/// previous checkpoint when there is one.
fn summary_preamble(ctx: &CheckpointContext<'_>) -> String {
    let mut preamble = SUMMARY_PREAMBLE.to_string();
    if let Some(instruction) = ctx.instruction {
        preamble.push_str(
            "\n\nThe user asked for this compaction to focus on the following. \
             Weight it in every section, keep the detail it asks for even at the \
             cost of brevity, and keep every constraint and rejected approach \
             the transcript recorded:\n\n",
        );
        preamble.push_str(instruction);
    }
    if ctx.previous.is_some() {
        preamble.push_str(
            "\n\nAn earlier model wrote the previous checkpoint of this session, \
             whose messages are already gone. Carry forward everything in it that \
             still matters, correct anything the transcript contradicts, and drop \
             only what is clearly settled. Do not compress it into a shorter \
             restatement.",
        );
    }
    preamble
}

/// A compaction plan: the message span `[start, cut)` to summarize, with the
/// verbatim tail `[cut, len)` kept for the next request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionPlan {
    /// Index where the summarized head begins: the previous summary message
    /// when one exists (folded in as prior context so its coverage carries
    /// into the new summary), else the session start.
    pub start: usize,
    /// Index where the verbatim tail begins.
    pub cut: usize,
    /// How many messages are summarized (`cut - start`).
    pub summarized: usize,
    /// How many messages are kept verbatim.
    pub kept: usize,
    /// The estimated size of the retained tail: what the next request carries
    /// word for word.
    pub kept_tokens: u64,
    /// Whether the tail begins inside a turn rather than at a user message,
    /// which happens only when no whole-turn tail fits the ceiling. The
    /// summarized region still ends on a message boundary and every tool call
    /// keeps its results, so nothing is orphaned.
    pub split_turn: bool,
    /// The most the tail was allowed to claim.
    pub ceiling: u64,
}

impl CompactionPlan {
    /// Whether the retained tail is larger than the policy allows.
    ///
    /// It is possible only when the newest message alone is over the ceiling,
    /// because there is no later boundary to move the cut to. Callers should
    /// surface it rather than pretend the budget was honored: a compaction that
    /// leaves the session over budget fires again on the next turn.
    pub fn over_ceiling(&self) -> bool {
        self.kept_tokens > self.ceiling
    }
}

/// Select the split point: keep the most recent messages verbatim within the
/// `keep_recent_tokens` tail budget and summarize everything before it.
///
/// The head a compaction resumes from, supplied by the caller.
///
/// It is a parameter rather than something this function infers from the rows:
/// a checkpoint is not on the message tree, so a projected session has no
/// `summary` row to find, and inferring one meant every compaction after the
/// first re-summarized the whole session with no memory of what had already been
/// distilled.
///
/// Four rules decide the cut, and each exists to stop a specific way a
/// compaction loses work it meant to keep:
///
/// - **The tail ends at a turn.** A cut lands on a user message whenever one
///   fits, so the model resumes on a request rather than on a reply whose
///   question was already summarized away.
/// - **The turn floor is a preference, bounded.** `MIN_TAIL_TURNS` recent turns
///   are widened back into the tail only while it stays under the ceiling. One
///   agentic turn can run to a hundred tool calls, and an unconditional floor
///   lets a single turn swallow the whole budget — which is how a compaction
///   ends up keeping everything it meant to free.
/// - **A compaction replaces at least what it keeps.** The ceiling is twice the
///   budget and never more than half the span, so a tail sized from a large
///   window cannot cover nearly a whole short transcript and leave a checkpoint
///   that replaced a couple of messages.
/// - **An unaffordable tail shrinks rather than promising.** When the snapped
///   cut still keeps more than the ceiling, it moves forward to the first
///   boundary that fits and the plan reports `split_turn`; when even that is
///   impossible it reports `over_ceiling`.
///
/// When the whole span fits the budget the tail is floored at
/// `MIN_TAIL_MESSAGES` messages so a small-history overflow still has a head to
/// summarize; a span that reaches the budget keeps whatever the budget affords,
/// even fewer messages than the floor. `None` when there is no summarizable
/// span (too few messages, or nothing new since the previous summary before the
/// tail).
///
/// A message costs its text plus the tool activity it stands for (`records`):
/// the kept tail is what the next request actually carries, and a turn's tool
/// outputs can dwarf its text. Measuring text alone would keep a tail many times
/// over the budget while reporting nothing left to compact.
///
/// Every message boundary is a safe cut here, which is why this carries none of
/// the pending-call bookkeeping a transcript with one message per call needs:
/// tool calls and their results live in `tool_records` and are replayed inside
/// the assistant row that made them, so a cut between two rows cannot strand a
/// result from its call.
pub fn select_plan(
    messages: &[StoredMessage],
    records: &[ToolRecord],
    keep_recent_tokens: u64,
    start: usize,
) -> Option<CompactionPlan> {
    let len = messages.len();
    if len <= MIN_TAIL_MESSAGES || keep_recent_tokens == 0 || start >= len {
        return None;
    }
    let boundaries = turn_boundaries(messages, start);
    if boundaries.is_empty() {
        return None;
    }

    // One pass of estimates, so every range below is a subtraction rather than a
    // rescan: a long session holds thousands of messages and a compaction should
    // not revisit each of them once per candidate cut.
    let tool = tool_tokens(messages, records);
    let mut prefix: Vec<u64> = Vec::with_capacity(len + 1);
    prefix.push(0);
    for (at, message) in messages.iter().enumerate() {
        let cost = shuvarie_llm::estimate_text_tokens(&message.content)
            + tool.get(at).copied().unwrap_or(0);
        let total = prefix.last().copied().unwrap_or(0).saturating_add(cost);
        prefix.push(total);
    }
    let total = prefix.last().copied().unwrap_or(0);
    let kept = |at: usize| total.saturating_sub(prefix.get(at).copied().unwrap_or(0));

    // Walk back from the newest message until the tail budget is met, then snap
    // forward to the first turn boundary at or after it: a cut placed mid-turn
    // leaves the model resuming on a reply whose request is already gone.
    let mut cut = None;
    for at in (start..len).rev() {
        if kept(at) >= keep_recent_tokens {
            cut = Some(snap_forward(&boundaries, at));
            break;
        }
    }
    // The whole span fits the budget, so nothing here would free a meaningful
    // amount; the floor keeps a small-history overflow compactable. Without it a
    // session sitting over budget would report nothing to compact. When the walk
    // did reach the budget its cut stands even if it keeps fewer than
    // `MIN_TAIL_MESSAGES` messages: flooring back up would hold a tail the budget
    // cannot afford, and once the previous summary sits exactly
    // `MIN_TAIL_MESSAGES` back the floored cut lands on it and the head is empty.
    // Every later overflow, and every `/compact`, would then report nothing to
    // compact while the session sat over budget and unable to shrink.
    let mut cut = cut.unwrap_or_else(|| snap_forward(&boundaries, len - MIN_TAIL_MESSAGES));

    let ceiling = ceiling_for(keep_recent_tokens, kept(start));
    while count_turns(messages.get(cut..).unwrap_or_default()) < MIN_TAIL_TURNS {
        let Some(previous) = snap_backward(&boundaries, cut) else {
            break;
        };
        if previous >= cut || kept(previous) > ceiling {
            break;
        }
        cut = previous;
    }

    // The ceiling is a post-condition, not only a limit on widening: without
    // this the cut above can land before a turn far larger than the budget.
    let mut split_turn = false;
    if kept(cut) > ceiling {
        let tightened = tighten(cut, len, &kept, ceiling);
        if tightened > cut {
            cut = tightened;
            split_turn = messages
                .get(cut)
                .is_some_and(|message| message.role != MsgRole::User);
        }
    }

    // A head holding nothing but the previous summary has nothing new to
    // summarize: folding a summary into itself rewrites it once per overflow
    // and frees nothing, so the caller is told there is no work rather than
    // given a plan that churns the summary.
    if !messages
        .get(start..cut)
        .unwrap_or_default()
        .iter()
        .any(|message| !message.summary)
    {
        return None;
    }

    (start < cut).then(|| CompactionPlan {
        start,
        cut,
        summarized: cut - start,
        kept: len - cut,
        kept_tokens: kept(cut),
        split_turn,
        ceiling,
    })
}

/// The most a compaction's tail may keep: twice the budget, and never more than
/// half the span being compacted — a compaction that keeps more than it replaces
/// frees nothing.
///
/// The share says nothing about a span that is *smaller* than the budget: half of
/// it would be a fraction of a message, and the post-condition would then demand
/// a cut so late that the tail kept a single message for no gain. That is the
/// small-history overflow, where the floor decides the cut instead.
fn ceiling_for(keep_recent_tokens: u64, span_tokens: u64) -> u64 {
    let twice = shuvarie_llm::tail_ceiling(keep_recent_tokens);
    if span_tokens < keep_recent_tokens {
        return twice;
    }
    twice.min(span_tokens / 2)
}

/// The indices a compaction prefers to cut at: every user message after `start`,
/// which keeps the summarized region a whole number of turns.
///
/// This format's tool results are not messages — they are `tool_records` replayed
/// inside the assistant row that made the calls — so every user row is a genuine
/// turn start and no further check is needed to know a cut there is safe.
fn turn_boundaries(messages: &[StoredMessage], start: usize) -> Vec<usize> {
    messages
        .iter()
        .enumerate()
        .skip(start.saturating_add(1))
        .filter(|(_, message)| message.role == MsgRole::User)
        .map(|(at, _)| at)
        .collect()
}

/// The first boundary at or after `at`, falling back to the last one when the
/// budget runs out past every boundary.
fn snap_forward(boundaries: &[usize], at: usize) -> usize {
    for &boundary in boundaries {
        if boundary >= at {
            return boundary;
        }
    }
    boundaries.last().copied().unwrap_or(at)
}

/// The last boundary strictly before `at`, or `None`.
fn snap_backward(boundaries: &[usize], at: usize) -> Option<usize> {
    boundaries.iter().copied().rfind(|&boundary| boundary < at)
}

/// How many turns `messages` opens.
fn count_turns(messages: &[StoredMessage]) -> usize {
    messages
        .iter()
        .filter(|message| message.role == MsgRole::User)
        .count()
}

/// Move a cut forward to the first index that fits the ceiling.
///
/// A later cut always keeps less, so the first one that fits keeps the most
/// context while still honoring the ceiling. The original cut stands when
/// nothing later fits: a working set that is too large beats a working set that
/// is gone.
fn tighten(cut: usize, len: usize, kept: &impl Fn(usize) -> u64, ceiling: u64) -> usize {
    for at in cut.saturating_add(1)..len {
        if kept(at) <= ceiling {
            return at;
        }
    }
    cut
}

/// Estimated tokens of the tool activity each message stands for: the calls it
/// made and the results answering them, which a request replays with the
/// message. Zero for a message that ran no tools.
fn tool_tokens(messages: &[StoredMessage], records: &[ToolRecord]) -> Vec<u64> {
    let index: std::collections::HashMap<u64, usize> = messages
        .iter()
        .enumerate()
        .map(|(i, m)| (m.id, i))
        .collect();
    let mut out = vec![0u64; messages.len()];
    for record in records {
        let Some(&at) = index.get(&record.message_id) else {
            continue;
        };
        out[at] += shuvarie_llm::estimate_text_tokens(&record.args_json)
            + shuvarie_llm::estimate_text_tokens(&record.output);
    }
    out
}

/// Serialize the head of the conversation into a transcript for the
/// summarizer. Each message becomes a role section with its content (cut to
/// [`BODY_MAX_CHARS`]); assistant sections are followed by the tool activity
/// that belongs to them (name, worker, truncated args and output). The
/// transcript ends with ground-truth file lists derived from `tool_records`.
/// `base_seq` is the dense message index of `messages[0]` in the full session,
/// used to match each record to its message.
pub fn serialize_head(
    messages: &[StoredMessage],
    tool_records: &[ToolRecord],
    base_seq: usize,
) -> String {
    serialize_head_with(messages, tool_records, base_seq, BODY_MAX_CHARS)
}

/// [`serialize_head`] with every message body and tool output kept whole, for the
/// copy spilled to disk.
///
/// The summarizer's copy is cut down because its request has to fit a window. The
/// spilled copy is what a checkpoint points at when it tells the next model to
/// read an exact quote rather than guess at it, so cutting it would make the
/// pointer lie about the one thing it exists for.
pub fn serialize_head_full(
    messages: &[StoredMessage],
    tool_records: &[ToolRecord],
    base_seq: usize,
) -> String {
    serialize_head_with(messages, tool_records, base_seq, usize::MAX)
}

fn serialize_head_with(
    messages: &[StoredMessage],
    tool_records: &[ToolRecord],
    base_seq: usize,
    body_cap: usize,
) -> String {
    let mut out = String::new();
    for (idx, m) in messages.iter().enumerate() {
        let role = match m.role {
            MsgRole::User => "User",
            MsgRole::Assistant => "Assistant",
            MsgRole::System => "System",
        };
        if m.summary {
            // The footer describes the previous generation of the session; a
            // summary of it would restate counts that are no longer true.
            let body = body(&m.content);
            out.push_str(&format!("### {role} (prior summary)\n{body}\n\n"));
            continue;
        }
        out.push_str(&format!("### {role}\n"));
        let content = truncate(&m.content, body_cap);
        out.push_str(content);
        if !content.ends_with('\n') {
            out.push('\n');
        }
        // Attachment notes: the transcript is text-only, so each attachment
        // becomes a one-line marker the summary can reference by name.
        for attachment in &m.attachments {
            out.push_str(&format!("[attachment: {}]\n", attachment.describe()));
        }
        if m.role == MsgRole::Assistant {
            for record in tool_records.iter().filter(|r| {
                r.message_seq as usize == base_seq + idx || r.message_id == messages[idx].id
            }) {
                push_tool_activity(&mut out, record, body_cap);
            }
        }
        out.push('\n');
    }
    push_file_sections(&mut out, tool_records);
    out
}

/// Append one tool call's activity to the transcript: a header line with the
/// tool name, worker tag, status, and truncated args, then the truncated
/// output when present.
fn push_tool_activity(out: &mut String, record: &ToolRecord, body_cap: usize) {
    let name = match &record.worker {
        Some(worker) => format!("{} ({worker})", record.name),
        None => record.name.clone(),
    };
    let status = if record.ok { "ok" } else { "failed" };
    let args = truncate(&record.args_json, TOOL_ARGS_MAX_CHARS);
    out.push_str(&format!("[{name} {status}] {args}\n"));
    let output = record.output.trim();
    if !output.is_empty() {
        out.push_str(truncate(output, body_cap));
        out.push('\n');
    }
}

/// Append ground-truth `<read-files>`/`<modified-files>` sections derived
/// from the span's tool records: path-bearing read tools contribute the read
/// list, and file changes from `write_file`/`edit_file`/`delete_file`
/// contribute the modified list. Paths are deduplicated in first-seen order;
/// sections are omitted when empty.
fn push_file_sections(out: &mut String, records: &[ToolRecord]) {
    let mut read: Vec<String> = Vec::new();
    let mut modified: Vec<String> = Vec::new();
    for record in records {
        match record.name.as_str() {
            "read_file" | "grep" | "glob" | "list_dir" | "lsp" => {
                if let Some(path) = args_path(record) {
                    push_unique(&mut read, path);
                }
            }
            "write_file" | "edit_file" | "delete_file" => {
                for path in changed_paths(&record.file_change) {
                    push_unique(&mut modified, path);
                }
            }
            _ => {}
        }
    }
    for (section, files) in [("read-files", &read), ("modified-files", &modified)] {
        if files.is_empty() {
            continue;
        }
        out.push_str(&format!("<{section}>\n"));
        for path in files {
            out.push_str(path);
            out.push('\n');
        }
        out.push_str(&format!("</{section}>\n\n"));
    }
}

/// The `path` argument of a tool call's JSON args, when present.
fn args_path(record: &ToolRecord) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(&record.args_json)
        .ok()?
        .get("path")?
        .as_str()
        .map(str::to_string)
}

/// Paths touched by a file change.
fn changed_paths(change: &Option<FileChange>) -> Vec<String> {
    match change {
        Some(FileChange::Edit { path, .. }) | Some(FileChange::Write { path, .. }) => {
            vec![path.clone()]
        }
        Some(FileChange::Delete { path, .. }) => vec![path.clone()],
        Some(FileChange::Patch { files }) => files
            .iter()
            .flat_map(|f| {
                let mut paths = vec![f.path.clone()];
                if let Some(moved_to) = &f.moved_to {
                    paths.push(moved_to.clone());
                }
                paths
            })
            .collect(),
        None => Vec::new(),
    }
}

fn push_unique(list: &mut Vec<String>, path: String) {
    if !list.contains(&path) {
        list.push(path);
    }
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let boundary = s
        .char_indices()
        .take(max)
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(max);
    &s[..boundary]
}

/// The transcript a summarizer is asked to read, cut to the window's region
/// limit when it is larger.
///
/// Some servers truncate an oversized request rather than reject it, which would
/// write a checkpoint that never saw most of what it replaced. The end of the
/// region is kept: the newest messages are the ones closest to the work in hand.
///
/// The budget is compared against the text's **character** count, because that is
/// what [`shuvarie_llm::estimate_text_tokens`] counts. Comparing it against the
/// byte length would cut a CJK or emoji transcript to about a third of the
/// tokens an English one of the same size gets.
fn cap_region(head_text: &str, limits: CompactionLimits) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;

    let limit = limits.region_limit();
    if limit == 0 {
        return Cow::Borrowed(head_text);
    }
    let budget =
        usize::try_from(limit.saturating_mul(CHARS_PER_TOKEN as u64)).unwrap_or(usize::MAX);
    let chars = head_text.chars().count();
    if chars <= budget {
        return Cow::Borrowed(head_text);
    }
    let skip = chars - budget;
    let start = head_text
        .char_indices()
        .nth(skip)
        .map(|(at, _)| at)
        .unwrap_or(head_text.len());
    Cow::Owned(format!(
        "[… {skip} earlier characters left out: this transcript is capped at about {limit} \
         tokens, and its newest part is kept …]\n{}",
        head_text.get(start..).unwrap_or_default()
    ))
}

/// Run the compaction summarizer via a single-shot worker call (no tools).
/// Returns the summary text, or an error string.
///
/// The request is budgeted like any other: the region is cut to what the window
/// can carry ([`cap_region`]), and the completion it asks for is capped to the
/// room the prompt leaves, because a provider applies its own generous default
/// otherwise and a request to summarize a nearly full session is rejected for
/// being too long.
///
/// [`CheckpointContext`] carries the rest of what a checkpoint is written from:
/// the focus a manual `/compact` asked for, the previous checkpoint to carry
/// forward, and the spilled transcript the summary should point at rather than
/// quote.
pub async fn summarize(
    client: &ProviderClient,
    model: &str,
    head_text: &str,
    ctx: &CheckpointContext<'_>,
) -> Result<String, String> {
    let head_text = cap_region(head_text, ctx.limits);
    let preamble = summary_preamble(ctx);
    let mut task = format!(
        "Summarize the following conversation transcript. Keep it concise and \
         information-dense, following the format in your instructions.\n\n---\n\
         {head_text}\n---"
    );
    if let Some(previous) = ctx.previous {
        task.push_str(&format!(
            "\n\n<previous_checkpoint>\n{previous}\n</previous_checkpoint>"
        ));
    }
    if let Some(path) = ctx.transcript {
        task.push_str(&format!(
            "\n\nThe full text of the conversation being replaced is saved at:\n\n{}\n\n\
             Do not copy that transcript into the summary. Record its path so the next model \
             can look something up verbatim instead of guessing at it.",
            path.display()
        ));
    }
    let prompt_tokens =
        shuvarie_llm::estimate_text_tokens(&preamble) + shuvarie_llm::estimate_text_tokens(&task);
    let (max_tokens, tight) = ctx.limits.checkpoint_tokens(prompt_tokens);
    if tight && let Some(events) = ctx.notices {
        let _ = events
            .send(crate::Event::CompactionNotice {
                text: format!(
                    "the window leaves room for only {max_tokens} tokens of checkpoint: this \
                     summary may be refused as too long"
                ),
            })
            .await;
    }
    let (activity_tx, mut activity_rx) = tokio::sync::mpsc::channel::<shuvarie_llm::StreamItem>(16);
    // Nothing consumes a compaction helper's activity stream: close the
    // receiver up front so a streaming reply larger than the channel cannot
    // block the worker on a full channel while the call is in flight.
    activity_rx.close();
    let usage = std::sync::Arc::new(std::sync::Mutex::new(shuvarie_llm::TokenUsage::default()));
    let result = {
        let req = shuvarie_llm::WorkerRequest {
            client: client.clone(),
            parent: "compaction".to_string(),
            model: model.to_string(),
            preamble,
            task,
            tools: Vec::new(),
            activity_tx,
            usage,
            max_turns: 2,
            context_budget: None,
            max_tokens: Some(max_tokens),
        };
        client.run_worker(&req).await
    };
    // The receiver is already closed: the drain is bounded by whatever was
    // buffered, and a sender kept alive inside a hook cannot hang it.
    while activity_rx.recv().await.is_some() {}
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuvarie_llm::TokenUsage;

    fn msg(role: MsgRole, content: &str) -> StoredMessage {
        StoredMessage {
            id: 0,
            parent_id: None,
            role,
            content: content.to_string(),
            reasoning: Vec::new(),
            text_segments: Vec::new(),
            interrupted: false,
            seq: 0,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            cost: 0.0,
            summary: false,
            request: TokenUsage::default(),
            model_code: None,
            scene: None,
            duration_ms: None,
            attachments: Vec::new(),
        }
    }

    fn summary_msg(content: &str) -> StoredMessage {
        let mut m = msg(MsgRole::Assistant, content);
        m.summary = true;
        m
    }

    #[test]
    fn serialize_head_notes_attachments_after_the_content() {
        let mut user = msg(MsgRole::User, "what's in these?");
        user.attachments = vec![
            shuvarie_llm::Attachment {
                kind: shuvarie_llm::AttachmentKind::Image,
                name: "screenshot.png".into(),
                media_type: "image/png".into(),
                size: 2_000,
                sha256: "a2".repeat(32),
            },
            shuvarie_llm::Attachment {
                kind: shuvarie_llm::AttachmentKind::Document,
                name: "report.docx".into(),
                media_type:
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document".into(),
                size: 512,
                sha256: "b3".repeat(32),
            },
        ];

        let out = serialize_head(&[user], &[], 0);
        assert!(
            out.contains(
                "### User\nwhat's in these?\n\
                 [attachment: image \"screenshot.png\" (image/png, 2.0 KiB)]\n\
                 [attachment: document \"report.docx\" \
                 (application/vnd.openxmlformats-officedocument.wordprocessingml.document, 512 B)]\n"
            ),
            "notes missing: {out}"
        );
    }

    fn record(name: &str, path: &str, message_seq: u64) -> ToolRecord {
        ToolRecord {
            name: name.to_string(),
            args_json: serde_json::json!({ "path": path }).to_string(),
            output: format!("contents of {path}"),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 0,
            message_seq,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: Vec::new(),
        }
    }

    /// The appendix is a record, not a summary: it names the files the span
    /// changed, how its commands ended, and which tasks are still open, so a
    /// successor cannot lose them to prose.
    #[test]
    fn the_appendix_records_what_the_span_did() {
        let mut edit = record("edit_file", "src/main.rs", 1);
        edit.file_change = Some(FileChange::Edit {
            path: "src/main.rs".into(),
            diff: Vec::new(),
            original: String::new(),
            new: String::new(),
        });
        let mut write = record("write_file", "src/lib.rs", 1);
        write.file_change = Some(FileChange::Write {
            path: "src/lib.rs".into(),
            content: String::new(),
            original: None,
        });
        let mut failed = shell("cargo test", false);
        failed.message_seq = 1;
        let mut ok = shell("cargo build", true);
        ok.message_seq = 1;
        let mut todo = record("todo", "", 1);
        // A replay rebuilds the list from the calls' own arguments.
        todo.args_json = serde_json::json!({
            "items": [
                { "op": "add", "text": "wire the projection" },
                { "op": "add", "text": "update the doc tests" },
                { "op": "update", "id": 2, "status": "done" },
            ],
        })
        .to_string();

        let appendix = appendix(&[edit, write, failed, ok, todo]).expect("a record");
        assert!(appendix.starts_with(RECORDS_OPEN), "{appendix}");
        assert!(appendix.contains("src/main.rs (edited)"), "{appendix}");
        assert!(appendix.contains("src/lib.rs (written)"), "{appendix}");
        assert!(appendix.contains("cargo test (failed)"), "{appendix}");
        assert!(appendix.contains("cargo build (ok)"), "{appendix}");
        // A failed command is what tells the next model not to repeat it, so it
        // is named before the ones that worked.
        assert!(
            appendix.find("cargo test").unwrap() < appendix.find("cargo build").unwrap(),
            "{appendix}"
        );
        assert!(appendix.contains("wire the projection"), "{appendix}");
        // A finished task is not something a successor has to pick up.
        assert!(!appendix.contains("update the doc tests"), "{appendix}");
        assert!(appendix.ends_with(RECORDS_CLOSE), "{appendix}");
    }

    /// The newest fact about a path is the one that holds.
    #[test]
    fn the_appendix_keeps_the_last_change_to_a_path() {
        let mut edit = record("edit_file", "src/a.rs", 1);
        edit.file_change = Some(FileChange::Edit {
            path: "src/a.rs".into(),
            diff: Vec::new(),
            original: String::new(),
            new: String::new(),
        });
        let mut delete = record("delete_file", "src/a.rs", 2);
        delete.file_change = Some(FileChange::Delete {
            path: "src/a.rs".into(),
            original: None,
        });

        let appendix = appendix(&[edit, delete]).expect("a record");
        assert!(
            appendix.contains("src/a.rs (deleted)"),
            "the newest change wins: {appendix}"
        );
        assert!(!appendix.contains("edited"), "{appendix}");
        assert_eq!(
            appendix.matches("src/a.rs").count(),
            1,
            "a path appears once: {appendix}"
        );
    }

    /// Nothing to record is nothing to say: the block is omitted rather than
    /// written empty.
    #[test]
    fn the_appendix_is_absent_when_nothing_happened() {
        assert!(appendix(&[]).is_none());
        assert!(appendix(&[record("read_file", "src/main.rs", 1)]).is_none());
    }

    /// Both generated blocks come off before a merge; the prose is what a later
    /// checkpoint carries forward.
    #[test]
    fn a_merge_strips_the_appendix_as_well_as_the_footer() {
        let footer = Info {
            replaced_messages: 2,
            replaced_tokens: 10,
            kept_messages: 1,
            kept_tokens: 5,
            transcript: None,
        }
        .render();
        let appendix = appendix(&{
            let mut edit = record("edit_file", "src/main.rs", 1);
            edit.file_change = Some(FileChange::Edit {
                path: "src/main.rs".into(),
                diff: Vec::new(),
                original: String::new(),
                new: String::new(),
            });
            [edit]
        })
        .expect("a record");
        let summary = format!("## Objective\nship it\n\n{appendix}\n\n{footer}");
        assert_eq!(body(&summary), "## Objective\nship it");
        // An appendix alone, with no footer, comes off too.
        assert_eq!(body(&format!("prose\n\n{appendix}")), "prose");
    }

    /// `shell` as a session records it: the command it ran and how it ended.
    fn shell(command: &str, ok: bool) -> ToolRecord {
        let mut record = record("run_shell", "", 0);
        record.args_json = serde_json::json!({ "command": command }).to_string();
        record.ok = ok;
        record
    }

    #[test]
    fn summary_preamble_appends_the_focus_instruction() {
        let limits = CompactionLimits {
            keep_recent_tokens: 20_000,
            window: 200_000,
        };
        let base = summary_preamble(&CheckpointContext {
            limits,
            instruction: None,
            previous: None,
            transcript: None,
            notices: None,
        });
        assert!(!base.contains("focus on the migration"));
        assert!(!base.contains("previous checkpoint"));

        let focused = summary_preamble(&CheckpointContext {
            limits,
            instruction: Some("focus on the migration plan"),
            previous: None,
            transcript: None,
            notices: None,
        });
        assert!(focused.starts_with(&base));
        assert!(focused.contains("focus on the migration plan"));

        let merged = summary_preamble(&CheckpointContext {
            limits,
            instruction: None,
            previous: Some("earlier work"),
            transcript: None,
            notices: None,
        });
        assert!(
            merged.contains("previous checkpoint"),
            "a merge says so: {merged}"
        );
    }

    /// The footer states what the checkpoint replaced, what it kept, and where
    /// the displaced text went, in a form a program reads and a form the model
    /// reads.
    #[test]
    fn the_footer_names_the_region_and_the_file() {
        let footer = Info {
            replaced_messages: 12,
            replaced_tokens: 3_400,
            kept_messages: 4,
            kept_tokens: 900,
            transcript: Some(std::path::PathBuf::from("/tmp/region.txt")),
        }
        .render();
        assert!(
            footer.starts_with("<compaction_info replaced_messages=\"12\""),
            "{footer}"
        );
        assert!(footer.contains("kept_tokens=\"900\""), "{footer}");
        assert!(
            footer.contains("transcript_path=\"/tmp/region.txt\""),
            "{footer}"
        );
        assert!(footer.contains("replaces 12 earlier messages"), "{footer}");
        assert!(
            footer.contains("read that file instead of guessing"),
            "{footer}"
        );
        assert!(footer.ends_with("</compaction_info>"), "{footer}");
    }

    /// The footer is generated, never model-written, and is stripped before a
    /// later compaction merges the summary: counts from the previous generation
    /// would otherwise be summarized again.
    #[test]
    fn the_footer_is_stripped_before_a_merge() {
        let footer = Info {
            replaced_messages: 2,
            replaced_tokens: 10,
            kept_messages: 1,
            kept_tokens: 5,
            transcript: None,
        }
        .render();
        let summary = format!("## Objective\nship it\n\n{footer}");
        assert_eq!(body(&summary), "## Objective\nship it");
        // A summary written before footers existed is its own body.
        assert_eq!(body("## Objective\nship it"), "## Objective\nship it");
        // An unterminated footer is left alone rather than swallowing the text.
        assert_eq!(
            body("## Objective\n<compaction_info"),
            "## Objective\n<compaction_info"
        );
    }

    /// A transcript the window can carry is summarized whole.
    #[test]
    fn cap_region_leaves_a_fitting_transcript_alone() {
        let limits = CompactionLimits {
            keep_recent_tokens: 20_000,
            window: 200_000,
        };
        let head = "a transcript that fits";
        assert_eq!(cap_region(head, limits), head);
    }

    /// An oversized region is cut rather than sent: some servers truncate such
    /// a request instead of rejecting it, which would write a checkpoint that
    /// never saw most of what it replaced. The newest part is what survives.
    #[test]
    fn cap_region_keeps_the_newest_part_of_an_oversized_transcript() {
        let limits = CompactionLimits {
            keep_recent_tokens: 1_000,
            window: 1_000, // a 60% region limit: 600 tokens, 2 400 chars
        };
        let head = format!("{}{}", "old ".repeat(2_000), "newest message");
        let capped = cap_region(&head, limits);
        assert!(capped.len() < head.len(), "the region was cut");
        assert!(
            capped.starts_with("[… "),
            "the cut is named: {}",
            &capped[..8]
        );
        assert!(
            capped.ends_with("newest message"),
            "the newest part is kept"
        );
    }

    /// An unknown window says nothing about how large a region may be, so it
    /// caps nothing.
    #[test]
    fn cap_region_caps_nothing_without_a_window() {
        let limits = CompactionLimits {
            keep_recent_tokens: 1_000,
            window: 0,
        };
        let head = "x".repeat(10_000);
        assert_eq!(cap_region(&head, limits), head);
    }

    /// The summarizer's completion is capped to the room its prompt leaves, so a
    /// nearly full session is not refused for being too long, and floored so a
    /// summary is still attempted when it barely fits.
    #[test]
    fn the_summarizer_budget_follows_the_window() {
        let limits = CompactionLimits {
            keep_recent_tokens: 20_000,
            window: 200_000,
        };
        assert_eq!(limits.checkpoint_tokens(10_000), (8_192, false));
        assert_eq!(limits.checkpoint_tokens(195_000), (5_000, false));
        assert_eq!(limits.checkpoint_tokens(199_500), (1_024, true));
        // Nothing known: the largest checkpoint worth writing.
        let unknown = CompactionLimits {
            keep_recent_tokens: 20_000,
            window: 0,
        };
        assert_eq!(unknown.checkpoint_tokens(50_000), (8_192, false));
    }

    #[test]
    fn select_plan_requires_more_than_min_tail() {
        let msgs: Vec<StoredMessage> = (0..MIN_TAIL_MESSAGES)
            .map(|_| msg(MsgRole::User, "hi"))
            .collect();
        assert!(select_plan(&msgs, &[], 20_000, 0).is_none());
        let bigger: Vec<StoredMessage> = (0..MIN_TAIL_MESSAGES + 3)
            .map(|_| msg(MsgRole::User, "hi"))
            .collect();
        let plan = select_plan(&bigger, &[], 20_000, 0).unwrap();
        assert_eq!(plan.start, 0);
        assert_eq!(
            plan.cut, 3,
            "small history floors at the message-count tail"
        );
    }

    /// The budget point lands on a reply, and the cut snaps forward to the next
    /// user message: a tail that begins on a reply leaves the model resuming an
    /// answer whose question was summarized away.
    #[test]
    fn select_plan_snaps_the_budget_cut_forward_to_a_turn() {
        // 100k-token replies (400k chars) at 1 and 3; the walk from the end stops
        // at index 3, which is a reply, so the tail must begin at the next user
        // message instead.
        let big = "x".repeat(400_000);
        let msgs: Vec<StoredMessage> = (0..8)
            .map(|i| {
                if i == 1 || i == 3 {
                    msg(MsgRole::Assistant, &big)
                } else {
                    msg(MsgRole::User, "hi")
                }
            })
            .collect();
        let plan = select_plan(&msgs, &[], 100_000, 0).unwrap();
        assert_eq!(plan.start, 0);
        assert_eq!(plan.cut, 4, "the cut snapped past the reply at 3");
        assert_eq!(plan.summarized, 4);
        assert_eq!(plan.kept, 4);
        assert!(!plan.split_turn, "a user message was available");
    }

    /// The turn floor widens the tail only while the ceiling affords it, because
    /// one agentic turn can otherwise stand in for the whole budget.
    #[test]
    fn select_plan_widens_to_the_turn_floor() {
        // Six turns of a free question and an expensive reply, so the budget
        // point is always a reply and snapping forward lands on the last turn.
        let msgs: Vec<StoredMessage> = (0..12)
            .map(|i| {
                if i % 2 == 0 {
                    msg(MsgRole::User, "q")
                } else {
                    msg(MsgRole::Assistant, &"x".repeat(400))
                }
            })
            .collect();
        let plan = select_plan(&msgs, &[], 100, 0).expect("a transcript over its budget");
        assert_eq!(
            plan.cut, 8,
            "one turn fit the budget, so the floor pulled in a second"
        );
        assert_eq!(plan.kept_tokens, 200, "two replies of 100 tokens each");
        assert!(
            !plan.over_ceiling(),
            "the widening stayed under the ceiling"
        );
    }

    /// A compaction replaces at least what it keeps: the ceiling is twice the
    /// budget and never more than half the span.
    #[test]
    fn select_plan_never_keeps_more_than_it_replaces() {
        let msgs: Vec<StoredMessage> = (0..40)
            .map(|i| {
                msg(
                    if i % 2 == 0 {
                        MsgRole::User
                    } else {
                        MsgRole::Assistant
                    },
                    &"x".repeat(400),
                )
            })
            .collect();
        // 4 000 tokens of span, a 1 000-token tail.
        let plan = select_plan(&msgs, &[], 1_000, 0).expect("a cut");
        assert!(
            plan.summarized >= plan.kept,
            "{} summarized against {} kept",
            plan.summarized,
            plan.kept
        );
        assert!(!plan.over_ceiling());
    }

    /// A turn too large to keep whole is cut inside rather than swallowing the
    /// budget, and the plan says so.
    #[test]
    fn select_plan_splits_a_turn_it_cannot_keep_whole() {
        // The last question alone is 250 tokens against a 25-token ceiling, and
        // the reply after it fits: the cut moves into the turn.
        let mut msgs: Vec<StoredMessage> = (0..5)
            .map(|i| {
                msg(
                    if i % 2 == 0 {
                        MsgRole::User
                    } else {
                        MsgRole::Assistant
                    },
                    "q",
                )
            })
            .collect();
        msgs[4] = msg(MsgRole::User, &"x".repeat(4_000));
        msgs.push(msg(MsgRole::Assistant, &"x".repeat(40)));

        let plan = select_plan(&msgs, &[], 100, 0).expect("a cut");
        assert!(plan.split_turn, "no whole-turn tail fits the ceiling");
        assert_eq!(plan.cut, 5, "the cut moved past the oversized question");
        assert!(!plan.over_ceiling(), "splitting honored the ceiling");
    }

    /// One message larger than the ceiling cannot be cut at all, and claiming
    /// otherwise would hide the case a caller needs told.
    #[test]
    fn select_plan_reports_a_tail_it_cannot_shrink() {
        let mut msgs: Vec<StoredMessage> = (0..4)
            .map(|i| {
                msg(
                    if i % 2 == 0 {
                        MsgRole::User
                    } else {
                        MsgRole::Assistant
                    },
                    "q",
                )
            })
            .collect();
        msgs.push(msg(MsgRole::Assistant, &"x".repeat(40_000)));

        let plan = select_plan(&msgs, &[], 100, 0).expect("a cut");
        assert!(
            plan.over_ceiling(),
            "a single 10k-token reply cannot be cut"
        );
        assert!(!plan.split_turn, "there is no interior boundary to move to");
    }

    /// The resume point is the caller's, not inferred from the rows: a projected
    /// checkpoint is off the message tree, so there is no `summary` row to find.
    #[test]
    fn select_plan_starts_where_the_caller_says() {
        let mut msgs: Vec<StoredMessage> = (0..10)
            .map(|i| msg(MsgRole::User, &format!("m{i}")))
            .collect();
        msgs[2] = summary_msg("prior summary");
        let plan = select_plan(&msgs, &[], 20_000, 2).unwrap();
        assert_eq!(plan.start, 2, "the head resumes at the caller's point");
        assert_eq!(plan.cut, 6, "floor tail applies from the span");
        assert_eq!(
            plan.summarized, 4,
            "only what the checkpoint does not cover"
        );
    }

    /// Rows before the caller's resume point are the previous checkpoint's
    /// business; a plan that starts there would summarize them a second time.
    #[test]
    fn select_plan_ignores_rows_before_the_resume_point() {
        let msgs: Vec<StoredMessage> = (0..12)
            .map(|i| msg(MsgRole::User, &format!("m{i}")))
            .collect();
        let first = select_plan(&msgs, &[], 20_000, 0).expect("a first cut");
        let second = select_plan(&msgs, &[], 20_000, first.cut).expect("a second cut");
        assert_eq!(
            second.start, first.cut,
            "the second pass resumes at the cut"
        );
        assert!(second.cut > second.start);
    }

    #[test]
    fn select_plan_none_when_nothing_is_left_after_the_resume_point() {
        let mut msgs: Vec<StoredMessage> = (0..8)
            .map(|i| msg(MsgRole::User, &format!("m{i}")))
            .collect();
        let len = msgs.len();
        msgs[len - 2] = summary_msg("recent summary");
        assert!(
            select_plan(&msgs, &[], 20_000, len - 2).is_none(),
            "the floor tail reaches the resume point, so nothing is left to summarize"
        );
    }

    #[test]
    fn select_plan_shrinks_a_tail_the_budget_cannot_afford() {
        // The state a compaction leaves behind when the tail budget is met by
        // the newest message alone: the previous summary sits exactly
        // `MIN_TAIL_MESSAGES` messages from the end. The tail already exceeds
        // the budget, so the walk's cut must stand — the head folds the
        // summary and the two messages the budget cannot keep. Flooring the
        // cut back to the summary would leave an empty head, and every later
        // compaction of this session (auto and `/compact` alike) would report
        // nothing to compact while the session sat over budget.
        let len = MIN_TAIL_MESSAGES + 3;
        let big = "x".repeat(400_000); // 100k tokens each
        let mut msgs: Vec<StoredMessage> = (0..len)
            .map(|i| msg(MsgRole::User, &format!("m{i}")))
            .collect();
        for slot in &mut msgs[len - 3..] {
            slot.content = big.clone();
        }
        msgs[len - MIN_TAIL_MESSAGES] = summary_msg("prior summary");

        let plan = select_plan(&msgs, &[], 20_000, len - MIN_TAIL_MESSAGES)
            .expect("a heavy tail still compacts");
        assert_eq!(plan.start, len - MIN_TAIL_MESSAGES, "starting where told");
        assert_eq!(
            plan.cut,
            len - 1,
            "the budget keeps only the newest message"
        );
        assert!(plan.cut > plan.start, "the head folds the summary in");
    }

    #[test]
    fn select_plan_counts_tool_activity_against_the_tail_budget() {
        // The tail is what the next request replays: a turn's tool output can
        // dwarf its text, so a tail the text estimate would keep whole must
        // still be cut when the calls and results it stands for fill the
        // budget.
        let mut msgs: Vec<StoredMessage> = (0..8)
            .map(|i| msg(MsgRole::User, &format!("m{i}")))
            .collect();
        msgs[6] = msg(MsgRole::Assistant, "looking");
        msgs[6].id = 70;
        let mut rec = record("read_file", "src/main.rs", 6);
        rec.message_id = 70;
        rec.output = "x".repeat(400_000); // 100k tokens of tool output

        let plan = select_plan(&msgs, &[rec.clone()], 100_000, 0).unwrap();
        assert_eq!(
            plan.cut, 7,
            "the tool-heavy reply's cut snaps to the next user message"
        );
        assert_eq!(plan.summarized, 7);
        let plan = select_plan(&msgs, &[], 100_000, 0).unwrap();
        assert_eq!(
            plan.cut, 4,
            "without the tool activity the same tail fits and floors"
        );
    }

    #[test]
    fn serialize_head_includes_tool_activity() {
        let mut messages = vec![msg(MsgRole::User, "go"), msg(MsgRole::Assistant, "looking")];
        messages[1].id = 7;
        let mut rec = record("read_file", "src/main.rs", 1);
        rec.worker = Some("explore".into());
        rec.output = "fn main() {}".repeat(2_000);
        let s = serialize_head(&messages, &[rec], 0);
        assert!(s.contains("[read_file (explore) ok]"), "{s}");
        assert!(
            s.contains(&"fn main() {}".repeat(166)),
            "output truncated to the char cap: {s}"
        );
        assert!(!s.contains(&"fn main() {}".repeat(167)), "{s}");
    }

    #[test]
    fn serialize_head_matches_records_by_message_id() {
        // A record whose message_seq drifted (deleted rows re-append with
        // higher seqs) still lands on its assistant message via message_id.
        let mut messages = vec![msg(MsgRole::User, "go"), msg(MsgRole::Assistant, "hi")];
        messages[1].id = 42;
        let mut rec = record("grep", "src", 99);
        rec.message_id = 42;
        let s = serialize_head(&messages, &[rec], 0);
        assert!(s.contains("[grep ok]"), "record matched by id: {s}");
    }

    #[test]
    fn serialize_head_appends_file_lists() {
        let messages = vec![msg(MsgRole::User, "go"), msg(MsgRole::Assistant, "hi")];
        let mut edit = record("edit_file", "src/lib.rs", 1);
        edit.file_change = Some(FileChange::Edit {
            path: "src/lib.rs".into(),
            diff: Vec::new(),
            original: String::new(),
            new: String::new(),
        });
        let records = vec![record("read_file", "src/main.rs", 1), edit];
        let s = serialize_head(&messages, &records, 0);
        assert!(
            s.contains("<read-files>\nsrc/main.rs\n</read-files>"),
            "{s}"
        );
        assert!(
            s.contains("<modified-files>\nsrc/lib.rs\n</modified-files>"),
            "{s}"
        );
    }

    #[test]
    fn file_lists_dedup_paths() {
        let mut messages = vec![msg(MsgRole::User, "go"), msg(MsgRole::Assistant, "hi")];
        messages[1].id = 1;
        let records = vec![
            record("read_file", "src/main.rs", 1),
            record("grep", "src/main.rs", 1),
        ];
        let s = serialize_head(&messages, &records, 0);
        let read_section = s
            .split("<read-files>\n")
            .nth(1)
            .and_then(|rest| rest.split("</read-files>").next())
            .unwrap_or_default();
        assert_eq!(
            read_section.matches("src/main.rs").count(),
            1,
            "read list deduplicated: {s}"
        );
    }

    /// The summary request carries a cut-down copy so it fits the window; the
    /// copy spilled to disk is what the checkpoint points at for an exact quote,
    /// so it keeps every word or the pointer lies.
    #[test]
    fn the_spilled_copy_keeps_text_the_summary_drops() {
        let long = "x".repeat(BODY_MAX_CHARS + 5_000);
        let m = msg(MsgRole::User, &long);
        let summary = serialize_head(std::slice::from_ref(&m), &[], 0);
        let spill = serialize_head_full(&[m], &[], 0);
        assert!(
            summary.len() < long.len(),
            "the summarizer's copy is cut to the cap"
        );
        assert!(
            spill.len() >= long.len(),
            "the spilled copy keeps every character"
        );
    }

    /// A transcript is budgeted in the unit it is measured in. Comparing the
    /// byte length against a character budget cut a CJK session to about a third
    /// of the tokens an English one of the same size got.
    #[test]
    fn cap_region_budgets_in_characters_not_bytes() {
        let limits = CompactionLimits {
            keep_recent_tokens: 1_000,
            window: 1_000, // a 60% region limit: 600 tokens, 2 400 characters
        };
        // 2 000 three-byte characters: 6 000 bytes, but only 2 000 of the
        // characters the estimate counts.
        let head = "字".repeat(2_000);
        assert_eq!(
            cap_region(&head, limits).as_ref(),
            head.as_str(),
            "a region inside the character budget is not cut"
        );
    }

    /// The path comes from a user-set directory, so it must not be able to move
    /// the cut a later merge makes.
    #[test]
    fn a_transcript_path_cannot_break_the_footer() {
        let footer = Info {
            replaced_messages: 2,
            replaced_tokens: 10,
            kept_messages: 1,
            kept_tokens: 5,
            transcript: Some(std::path::PathBuf::from("/tmp/a\"b</compaction_info>/c")),
        }
        .render();
        assert_eq!(
            footer.matches(INFO_CLOSE).count(),
            1,
            "one closing tag, whatever the path holds: {footer}"
        );
        assert!(
            !footer.contains('"') || footer.starts_with(INFO_OPEN),
            "{footer}"
        );
        let summary = format!("## Objective\nship it\n\n{footer}");
        assert_eq!(body(&summary), "## Objective\nship it");
    }

    #[test]
    fn serialize_head_truncates_long_content() {
        let long = "x".repeat(BODY_MAX_CHARS + 100);
        let m = msg(MsgRole::User, &long);
        let s = serialize_head(&[m], &[], 0);
        assert!(s.contains("### User"));
        assert!(s.len() < long.len() + 100);
    }

    #[test]
    fn serialize_head_marks_prior_summary() {
        let m = summary_msg("## Objective\nDo stuff");
        let s = serialize_head(&[m], &[], 0);
        assert!(s.contains("prior summary"));
    }
}
