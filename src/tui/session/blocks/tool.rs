use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Instant;

use ratatui::prelude::*;
use serde_json::Value;
use shuvarie_core::tools::todos::{TodoStatus, done_total, parse_items};
use shuvarie_llm::{DiffLine, FileChange, PatchFileKind};
use unicode_width::UnicodeWidthStr;

use super::{
    TITLE_COLLAPSE_LINES, format_duration_ms, hides_output_when_collapsed, shell_command_rows,
    shows_elapsed, title_collapsible, title_rows,
};
use crate::tui::session::blocks::{ChatEnv, Segment};
use crate::tui::session::segment::{BLOCK_PADDING, BodyChunk, BodySource, TextRows, text_width};
use crate::tui::session::virtualizer::{TurnEst, collapsed_rows, file_change_row_est};
use crate::tui::{spinner, theme};
use shuvarie_core::DiagnosticInfo;
use shuvarie_core::tool_record::ToolRecord;

const COLLAPSED_OUTPUT_LINES: usize = 5;

/// Script rows a collapsed code listing shows. The code defaults to expanded
/// (a script is the content of a `codemode` call and is visible nowhere else),
/// so this is the cap for when a reader collapses it deliberately.
const COLLAPSED_CODE_LINES: usize = 10;

/// Indent of a multi-line title's continuation rows: the two columns of the
/// status glyph and its space plus the `$ ` prompt, so further command lines
/// line up under the first one.
const TITLE_INDENT: &str = "    ";

#[derive(Debug, Clone, PartialEq)]
pub enum ToolStatus {
    /// The call is executing: rig gave it a concurrency slot and its body is
    /// running.
    Running,
    /// The call was emitted for the batch but has not begun: the calls before
    /// it still hold every tool-concurrency slot, so it waits its turn.
    Waiting,
    Ok,
    Failed,
    /// The call never finished: killed by the shell timeout or cut off when
    /// its turn was interrupted. Shown as a stop, not a failure — the tool
    /// did not get the chance to succeed or fail.
    Killed,
}

pub enum ToolMessage {
    Output {
        stdout: String,
        stderr: String,
    },
    /// The call wrote its change while still running (the edit tools stream
    /// the diff before any post-write diagnostics wait): show it now, with
    /// the live diagnostics column refreshing as the server publishes.
    FileChange(FileChange),
    /// The running call is blocked waiting on something external (e.g. the
    /// language server publishing diagnostics for a file it just wrote):
    /// show a spinner row at the bottom of the block naming what it waits
    /// for. The finish and the kill clear it.
    Waiting(String),
    Finish {
        ok: bool,
        output: String,
        stderr: String,
        file_change: Option<FileChange>,
        duration_ms: u64,
    },
    /// A queued call's turn came: rig freed a slot for it and it is running
    /// now. A no-op for a call that was running already.
    Run,
    /// The turn was cut while this call was still running: stop the spinner
    /// and mark the block killed, keeping whatever output streamed so far.
    Kill,
}

/// One agent tool call: status, human-readable header, collapsible output
/// rows, optional diff review, and LSP diagnostics. Owns its own collapse
/// state (`question` blocks default to expanded once finished). `call_id` is
/// the provider's per-call id (empty for persisted records) — finishes match
/// their block by it when a model batches several calls of one tool.
pub struct ToolBlock {
    name: String,
    args: String,
    parsed_args: OnceLock<Value>,
    call_id: String,
    status: ToolStatus,
    output: String,
    stderr: String,
    /// Whether the body's output rows are expanded.
    expanded: bool,
    /// Whether the code listing's rows are expanded — a separate axis from
    /// `expanded`, because a `codemode` block's script and its result are read
    /// for different reasons: the code is what ran (shown whole by default),
    /// the output is what came back (collapsed until asked for).
    code_expanded: bool,
    /// Whether a multi-line title's hidden lines are expanded: the title's own
    /// control, independent of the body's `expanded`.
    title_expanded: bool,
    file_change: Option<FileChange>,
    /// What the running call is blocked waiting on, shown as a spinner row at
    /// the bottom of the block while it is set (`None` when not waiting).
    waiting_for: Option<String>,
    started_at: Option<Instant>,
    duration_ms: u64,
    /// Bumped whenever output, stderr, status, or expansion change: the key
    /// for the cached body chunks and estimate.
    body_rev: u64,
    /// Body chunks (everything between the header and the elapsed row) keyed
    /// by `(width, env_rev, body_rev)`: the header and the elapsed row change
    /// per spinner frame, the body only on content/expansion/diagnostic
    /// changes.
    body: RefCell<Option<CachedBody>>,
    est_cache: RefCell<Option<(u64, TurnEst)>>,
}

#[derive(Clone)]
struct CachedBody {
    width: u16,
    env_rev: u64,
    body_rev: u64,
    chunks: Rc<[BodyChunk]>,
}

impl ToolBlock {
    pub fn new(name: impl Into<String>, args: String, call_id: Option<String>) -> Self {
        Self {
            name: name.into(),
            args,
            parsed_args: OnceLock::new(),
            call_id: call_id.unwrap_or_default(),
            status: ToolStatus::Running,
            output: String::new(),
            stderr: String::new(),
            expanded: false,
            code_expanded: true,
            title_expanded: false,
            file_change: None,
            waiting_for: None,
            started_at: Some(Instant::now()),
            duration_ms: 0,
            body_rev: 0,
            body: RefCell::new(None),
            est_cache: RefCell::new(None),
        }
    }

    /// Open the block queued rather than running: the call was announced with
    /// the batch but rig has not given it a concurrency slot yet. The header
    /// holds a still `◇` until [`ToolMessage::Run`] opens its turn, and the
    /// block carries no clock — waiting is not time the call spent running.
    pub fn queued(mut self) -> Self {
        self.status = ToolStatus::Waiting;
        self.started_at = None;
        self
    }

    pub fn from_record(record: &ToolRecord) -> Self {
        Self {
            name: record.name.clone(),
            args: record.args_json.clone(),
            parsed_args: OnceLock::new(),
            call_id: String::new(),
            status: if record.killed {
                ToolStatus::Killed
            } else {
                finish_status(record.ok, &record.name, &record.output)
            },
            output: record.output.clone(),
            stderr: record.stderr.clone(),
            expanded: false,
            code_expanded: true,
            title_expanded: false,
            file_change: record.file_change.clone(),
            waiting_for: None,
            started_at: None,
            duration_ms: record.duration_ms,
            body_rev: 0,
            body: RefCell::new(None),
            est_cache: RefCell::new(None),
        }
    }

    /// The call args parsed once: `args` never changes after construction.
    fn args_value(&self) -> &Value {
        self.parsed_args
            .get_or_init(|| serde_json::from_str(&self.args).unwrap_or(Value::Null))
    }

    /// The fallback match for an event that carries no call id: by name. An
    /// event with a call id resolves by it instead (see `with_running_tool`),
    /// so batched calls of one tool never cross-match.
    pub fn matches(&self, name: &str, call_id: Option<&str>) -> bool {
        if self.name != name {
            return false;
        }
        match (self.call_id(), call_id) {
            (Some(own), Some(id)) if !id.is_empty() => own == id,
            _ => true,
        }
    }

    /// Mark a finished block killed: the transcript item's call never returned
    /// (a subagent spawn was cut off mid-call).
    pub(super) fn mark_killed(&mut self) {
        self.status = ToolStatus::Killed;
        self.body_rev += 1;
    }

    /// The provider call id this block was started with, if any.
    pub fn call_id(&self) -> Option<&str> {
        (!self.call_id.is_empty()).then_some(self.call_id.as_str())
    }

    /// Whether the call is still in flight — running, or queued waiting for a
    /// concurrency slot. Events (a finish, a streamed shell chunk, the turn's
    /// kill) resolve to a block by this; only [`Self::is_running`] animates.
    pub fn is_active(&self) -> bool {
        matches!(self.status, ToolStatus::Running | ToolStatus::Waiting)
    }

    /// Whether the call is executing right now (its header spins).
    pub fn is_running(&self) -> bool {
        self.status == ToolStatus::Running
    }

    /// Whether the call is queued for a concurrency slot (its header shows the
    /// waiting glyph, static — nothing of the call has begun).
    pub fn is_waiting(&self) -> bool {
        self.status == ToolStatus::Waiting
    }

    /// Whether the block carries its bottom meta row: only the long-running
    /// tools, and not while the call is still queued — a queued call has not
    /// begun, so the row appears (at `0.0s`) when its turn comes rather than
    /// counting a wait that is not its own time.
    fn shows_elapsed_row(&self) -> bool {
        shows_elapsed(&self.name) && !self.is_waiting()
    }

    /// Flip the collapse state of the output rows.
    pub(super) fn toggle(&mut self) {
        self.expanded = !self.expanded;
        self.body_rev += 1;
    }

    /// Flip the code listing's rows — a separate axis from the output: a
    /// `codemode` block's script is shown in full by default while its result
    /// stays collapsed, and each collapses on its own.
    pub(super) fn toggle_code(&mut self) {
        self.code_expanded = !self.code_expanded;
        self.body_rev += 1;
    }

    pub(super) fn set_code_expanded(&mut self, expanded: bool) {
        if self.code_expanded != expanded {
            self.code_expanded = expanded;
            self.body_rev += 1;
        }
    }

    pub(super) fn is_code_expanded(&self) -> bool {
        self.code_expanded
    }

    /// Whether the code listing holds more rows than the collapse cap, so it is
    /// worth offering a control for it.
    pub(super) fn code_collapsible(&self) -> bool {
        self.codemode_script()
            .is_some_and(|script| script.lines().count() > COLLAPSED_CODE_LINES)
    }

    pub(super) fn set_expanded(&mut self, expanded: bool) {
        if self.expanded != expanded {
            self.expanded = expanded;
            self.body_rev += 1;
        }
    }

    pub(super) fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// Flip the title's hidden lines. Only meaningful for a header whose title
    /// outgrew [`TITLE_COLLAPSE_LINES`] (see [`Self::title_collapsible`]); the
    /// bump re-keys the estimate cache and rebuilds the body, both of which
    /// live behind `body_rev`.
    pub(super) fn toggle_title(&mut self) {
        self.title_expanded = !self.title_expanded;
        self.body_rev += 1;
    }

    pub(super) fn set_title_expanded(&mut self, expanded: bool) {
        if self.title_expanded != expanded {
            self.title_expanded = expanded;
            self.body_rev += 1;
        }
    }

    pub(super) fn is_title_expanded(&self) -> bool {
        self.title_expanded
    }

    /// Whether the header's title holds more lines than the collapse cap and
    /// so carries its own expand/collapse control.
    pub(super) fn title_collapsible(&self) -> bool {
        title_collapsible(&self.name, self.args_value())
    }

    /// Estimated row counters mirroring [`Self::view`]: header, collapse state
    /// (which follows `expanded` — `question`/`todo` flip it on finish), file
    /// change rows, and the elapsed meta row for `shows_elapsed` tools. LSP
    /// diagnostics rows are environment-dependent and not estimated. Cached
    /// per `body_rev` — streaming output updates are the only frequent bumps.
    pub(super) fn est(&self) -> TurnEst {
        if let Some((rev, est)) = self.est_cache.borrow().as_ref()
            && *rev == self.body_rev
        {
            return *est;
        }
        let est = self.compute_est();
        *self.est_cache.borrow_mut() = Some((self.body_rev, est));
        est
    }

    fn compute_est(&self) -> TurnEst {
        let mut est = TurnEst {
            tool_count: 1,
            padding_rows: 2 * u32::from(BLOCK_PADDING.1),
            tool_header_width: (self.name.chars().count() + 1) as u32
                + UnicodeWidthStr::width(self.args.as_str()).min(120) as u32,
            tool_rows: u32::from(self.shows_elapsed_row()),
            ..TurnEst::default()
        };
        let output_rows = self.output.lines().count() as u32;

        match self.name.as_str() {
            "question" => {
                if self.expanded {
                    est.tool_rows += output_rows;
                }
            }
            "todo" => {
                // Mirrors `build_body`: item rows when the call rendered a
                // chapter, the raw output rows for a chapter overview or an
                // error.
                let rows = match parse_items(&self.output) {
                    Some(items) => items.len() as u32,
                    None => output_rows,
                };
                est.tool_rows += if self.expanded {
                    rows
                } else {
                    collapsed_rows(rows)
                };
            }
            "run_shell" => {
                let stderr_rows = self.stderr.lines().count() as u32;

                if self.expanded {
                    est.tool_rows += output_rows
                        .saturating_add(stderr_rows)
                        .saturating_add(u32::from(output_rows > 0 && stderr_rows > 0));
                } else if stderr_rows > 0 {
                    est.tool_rows += collapsed_rows(stderr_rows);
                } else {
                    est.tool_rows += collapsed_rows(output_rows);
                }
            }
            _ if self.expanded => {
                est.tool_rows += output_rows;
            }
            _ => {
                let hidden =
                    self.status == ToolStatus::Ok && hides_output_when_collapsed(&self.name);
                if !hidden {
                    est.tool_rows += collapsed_rows(output_rows);
                }
            }
        }
        // A `codemode` body leads with the script listing, which the arms above
        // do not know about: the rows shown (the whole script, or the collapsed
        // cap plus its hint), then the blank separator. This follows
        // `code_expanded`, not `expanded` — the two axes are independent.
        if self.name == "codemode" {
            let total = self
                .codemode_script()
                .map_or(0, |script| script.lines().count());
            if total > 0 {
                let shown = if self.code_expanded {
                    total
                } else {
                    total.min(COLLAPSED_CODE_LINES)
                };
                est.tool_rows += shown as u32 + u32::from(shown < total) + 1;
            }
        }
        // A multi-line title costs one header row per line: the row every tool
        // header is already counted for (`tool_count`) plus the rest.
        est.tool_rows +=
            title_rows(&self.name, self.args_value(), self.title_expanded).saturating_sub(1);
        if let Some(change) = &self.file_change {
            est.tool_rows += file_change_row_est(change);
        }
        // The bottom waiting row a blocked running call shows.
        if self.is_running() && self.waiting_for.is_some() {
            est.tool_rows += 1;
        }
        est
    }

    pub fn bg(&self) -> Color {
        match self.status {
            // A queued call is in flight like a running one: the same block
            // background, with the header glyph telling the two apart.
            ToolStatus::Running | ToolStatus::Waiting => theme::running_bg(),
            ToolStatus::Ok => theme::success_bg(),
            ToolStatus::Killed => theme::warning_bg(),
            ToolStatus::Failed => theme::error_bg(),
        }
    }

    pub fn update(&mut self, msg: ToolMessage) -> bool {
        match msg {
            ToolMessage::Output { stdout, stderr } => {
                if !self.is_running() {
                    return false;
                }
                self.output = stdout;
                self.stderr = stderr;
                self.body_rev += 1;
                true
            }
            ToolMessage::FileChange(file_change) => {
                if !self.is_active() || self.file_change == Some(file_change.clone()) {
                    return false;
                }
                self.file_change = Some(file_change);
                self.body_rev += 1;
                true
            }
            ToolMessage::Waiting(waiting_for) => {
                if !self.is_active() || self.waiting_for.as_deref() == Some(waiting_for.as_str()) {
                    return false;
                }
                self.waiting_for = Some(waiting_for);
                self.body_rev += 1;
                true
            }
            ToolMessage::Finish {
                ok,
                output,
                stderr,
                file_change,
                duration_ms,
            } => {
                if !self.is_active() {
                    return false;
                }
                self.status = finish_status(ok, &self.name, &output);
                self.output = output;
                self.stderr = stderr;
                self.file_change = file_change;
                self.waiting_for = None;
                self.started_at = None;
                self.duration_ms = duration_ms;
                self.expanded = self.status != ToolStatus::Killed
                    && (self.name == "question" || self.name == "todo");
                self.body_rev += 1;
                true
            }
            ToolMessage::Run => {
                if !self.is_waiting() {
                    return false;
                }
                self.status = ToolStatus::Running;
                // The clock starts with the run, not the batch's announcement:
                // the wait in the queue is not time this call spent running.
                self.started_at = Some(Instant::now());
                // The header swaps its waiting glyph for the spinner, the body
                // gains the elapsed meta row, and a `question` block's body its
                // asking note: the bump keys the body and estimate caches so
                // none of them survives the handover. (Registering the header as
                // a spinner slot is the turn's job, on its rev.)
                self.body_rev += 1;
                true
            }
            ToolMessage::Kill => {
                if !self.is_active() {
                    return false;
                }
                self.status = ToolStatus::Killed;
                self.waiting_for = None;
                self.duration_ms = self
                    .started_at
                    .take()
                    .map(|started| started.elapsed().as_millis() as u64)
                    .unwrap_or(self.duration_ms);
                self.body_rev += 1;
                true
            }
        }
    }

    pub(super) fn view(&self, width: u16, env: &ChatEnv) -> Segment {
        let body = self.cached_body(width, env);
        let inner_w = width.saturating_sub(2 * BLOCK_PADDING.0).max(8) as usize;
        let mut chunks = Vec::with_capacity(body.len() + 2);
        chunks.push(BodyChunk::fixed(self.header_lines(inner_w)));
        chunks.extend(body.iter().cloned());
        if self.shows_elapsed_row() {
            chunks.push(BodyChunk::fixed(vec![elapsed_line(self)]));
        }
        if let Some(line) = waiting_line(self) {
            chunks.push(BodyChunk::fixed(vec![line]));
        }
        Segment {
            chunks,
            bg: Some(self.bg()),
            padding: BLOCK_PADDING,
            hit: None,
            media_hits: Vec::new(),
            trim: false,
        }
    }

    /// The body chunks between the header and the elapsed row, keyed by
    /// `(width, env_rev, body_rev)` so spinner frames reuse them unchanged.
    fn cached_body(&self, width: u16, env: &ChatEnv) -> Rc<[BodyChunk]> {
        if let Some(cached) = self.body.borrow().as_ref()
            && cached.width == width
            && cached.env_rev == env.rev
            && cached.body_rev == self.body_rev
        {
            return cached.chunks.clone();
        }
        let chunks: Rc<[BodyChunk]> = self.build_body(width, env).into();
        *self.body.borrow_mut() = Some(CachedBody {
            width,
            env_rev: env.rev,
            body_rev: self.body_rev,
            chunks: chunks.clone(),
        });
        chunks
    }

    fn build_body(&self, width: u16, env: &ChatEnv) -> Vec<BodyChunk> {
        let count_width = text_width(width, BLOCK_PADDING);
        let is_shell = self.name == "run_shell";
        let mut body = BodyBuilder::new(count_width);
        if self.name == "question" {
            push_question_block_lines(&mut body, self);
        } else if self.name == "todo" {
            match parse_items(&self.output) {
                Some(items) => push_todo_rows(&mut body, &items, self.expanded),
                None => {
                    push_output_rows(self, &mut body, false);
                }
            }
        } else {
            if self.name == "codemode" {
                push_codemode_script(&mut body, self);
            }
            let has_output = push_output_rows(self, &mut body, is_shell);
            if let Some(change) = &self.file_change {
                if has_output {
                    body.fixed(Line::from(""));
                }
                push_file_change_rows(&mut body, change);
                let path = match change {
                    FileChange::Edit { path, .. } | FileChange::Write { path, .. } => {
                        Some(path.as_str())
                    }
                    FileChange::Patch { files, .. } => {
                        (files.len() == 1).then(|| files[0].path.as_str())
                    }
                    FileChange::Delete { .. } => None,
                };
                if let Some(path) = path {
                    push_diagnostics_lines(&mut body, env, path);
                }
            }
        }
        body.chunks
    }

    /// The header rows: the status glyph, the tool's title, and its right-
    /// aligned meta. Most tools title in a single row; a `run_shell` command's
    /// line feeds feed its title onto one row per line, and past
    /// [`TITLE_COLLAPSE_LINES`] lines it collapses behind a `… +N more lines`
    /// hint until expanded on the title's own control.
    fn header_lines(&self, inner_w: usize) -> Vec<Line<'static>> {
        let mut header: Vec<Span<'static>> = Vec::new();
        match self.status {
            ToolStatus::Running => header.push(spinner::spinner()),
            ToolStatus::Waiting => header.push(spinner::queued()),
            ToolStatus::Ok => header.push(Span::raw("✓").fg(theme::success()).bold()),
            ToolStatus::Failed => header.push(Span::raw("✗").fg(theme::error()).bold()),
            ToolStatus::Killed => header.push(Span::raw("⏹").fg(theme::warning()).bold()),
        }
        header.push(Span::raw(" "));

        let args = self.args_value();

        match self.name.as_str() {
            "run_shell" => return self.shell_header_lines(inner_w, header, args),
            "read_file" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                let range = (self.status == ToolStatus::Ok)
                    .then(|| read_file_range(args, &self.output))
                    .flatten();
                let avail = inner_w
                    .saturating_sub(self.name.chars().count() + 1)
                    .saturating_sub(20);
                let path_display: String = path.chars().take(avail).collect();
                header.push(Span::raw(self.name.clone()).fg(theme::text()).bold());
                header.push(
                    Span::raw(format!(" {path_display}"))
                        .fg(theme::accent())
                        .bold(),
                );
                if let Some((start, end)) = range {
                    header
                        .push(Span::raw(format!(" · lines {start}–{end}")).fg(theme::text_muted()));
                }
            }
            "edit_file" | "write_file" | "delete_file" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                header.push(Span::raw(self.name.clone()).fg(theme::text()).bold());
                if !path.is_empty() {
                    let avail = inner_w.saturating_sub(spans_width(&header) + 1);
                    let path_display: String = path.chars().take(avail).collect();
                    header.push(
                        Span::raw(format!(" {path_display}"))
                            .fg(theme::accent())
                            .bold(),
                    );
                }
            }
            "codemode" => {
                // The script itself is the body's code listing; the header only
                // names the tool and says how long the script is.
                header.push(Span::raw(self.name.clone()).fg(theme::text()).bold());
                let lines = self
                    .codemode_script()
                    .map_or(0, |script| script.lines().count());
                if lines > 0 {
                    header.push(Span::raw(format!(" · {lines} lines")).fg(theme::text_muted()));
                }
                // A killed script is the one state the body cannot announce: it
                // stops mid-flight, so there is no result header saying how it
                // ended.
                if self.status == ToolStatus::Killed {
                    let text = "killed";
                    let pad = inner_w
                        .saturating_sub(spans_width(&header) + UnicodeWidthStr::width(text))
                        .max(1);
                    header.push(Span::raw(" ".repeat(pad)));
                    header.push(Span::raw(text).fg(theme::text_muted()));
                }
            }
            "question" | "apply_patch" => {
                header.push(Span::raw(self.name.clone()).fg(theme::text()).bold());
            }
            "skill" => {
                let skill_name = args.get("skill").and_then(Value::as_str).unwrap_or("");
                header.push(Span::raw(self.name.clone()).fg(theme::text()).bold());
                if !skill_name.is_empty() {
                    let avail = inner_w.saturating_sub(spans_width(&header) + 1);
                    let display: String = skill_name.chars().take(avail).collect();
                    header.push(Span::raw(format!(" {display}")).fg(theme::accent()).bold());
                }
                if let Some(resource) = args.get("path").and_then(Value::as_str) {
                    header.push(Span::raw(format!(" · {resource}")).fg(theme::text_muted()));
                }
            }
            "todo" => {
                header.push(Span::raw("todo").fg(theme::text()).bold());
                if let Some(summary) = todo_op_summary(args) {
                    header.push(Span::raw(format!(" {summary}")).fg(theme::text_muted()));
                }
                if let Some(items) = parse_items(&self.output) {
                    let (done, total) = done_total(&items);
                    let right_text = format!("{done}/{total} done");
                    let right_w = UnicodeWidthStr::width(right_text.as_str());
                    let pad = inner_w
                        .saturating_sub(spans_width(&header) + right_w)
                        .max(1);
                    header.push(Span::raw(" ".repeat(pad)));
                    header.push(Span::raw(right_text).fg(theme::text_muted()));
                }
            }
            _ => {
                header.push(Span::raw(self.name.clone()).fg(theme::text()).bold());
                if !self.args.is_empty() {
                    let avail = inner_w.saturating_sub(spans_width(&header) + 1);
                    let args_display: String = self
                        .args
                        .chars()
                        .take(avail)
                        .map(|c| if c == '\n' { ' ' } else { c })
                        .collect();
                    if !args_display.is_empty() {
                        header.push(Span::raw(format!(" {args_display}")).fg(theme::text_muted()));
                    }
                }
            }
        }
        vec![Line::from(header)]
    }

    /// The script a `codemode` call ran, as the model wrote it.
    fn codemode_script(&self) -> Option<&str> {
        self.args_value().get("script")?.as_str()
    }

    /// The `run_shell` header: `$ <first command line>` with its timeout/exit
    /// meta right-aligned, then one indented row per further command line. The
    /// command's own line feeds are what make the title multi-row; a title
    /// past the collapse cap hides its tail behind a hint row until expanded.
    fn shell_header_lines(
        &self,
        inner_w: usize,
        mut header: Vec<Span<'static>>,
        args: &Value,
    ) -> Vec<Line<'static>> {
        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
        let total = shell_command_rows(args);
        let collapsed = !self.title_expanded && total > TITLE_COLLAPSE_LINES;
        let shown = if collapsed {
            TITLE_COLLAPSE_LINES
        } else {
            total
        };
        let timeout = args.get("timeout_secs").and_then(Value::as_u64);
        let (status_label, _) = split_status_line(&self.output);
        let mut right: Vec<String> = Vec::new();
        if let Some(t) = timeout {
            right.push(format!("timeout={t}s"));
        }
        match status_label {
            Some(label) if label != "exit 0" => right.push(label),
            None if self.status == ToolStatus::Killed => right.push("killed".into()),
            _ => {}
        }
        let right_text = right.join(" · ");
        let right_w = UnicodeWidthStr::width(right_text.as_str());
        let mut command_lines = command.lines();
        let first = command_lines.next().unwrap_or("");
        header.push(Span::raw(format!("$ {first}")).fg(theme::text()).bold());
        if !right_text.is_empty() {
            let pad = inner_w
                .saturating_sub(spans_width(&header) + right_w)
                .max(1);
            header.push(Span::raw(" ".repeat(pad)));
            header.push(Span::raw(right_text).fg(theme::text_muted()));
        }
        let mut rows = vec![Line::from(header)];
        for line in command_lines.take(shown - 1) {
            rows.push(Line::from(vec![
                Span::raw(TITLE_INDENT),
                Span::raw(line.to_string()).fg(theme::text()),
            ]));
        }
        if collapsed {
            rows.push(Line::from(vec![
                Span::raw(TITLE_INDENT),
                Span::raw(format!("▸ … +{} more lines", total - TITLE_COLLAPSE_LINES))
                    .fg(theme::text_muted())
                    .italic(),
            ]));
        }
        rows
    }
}

/// Accumulates a tool body as chunks: structural lines merge into a running
/// fixed chunk, long source runs render as sliced chunks.
struct BodyBuilder {
    width: u16,
    chunks: Vec<BodyChunk>,
}

impl BodyBuilder {
    fn new(width: u16) -> Self {
        Self {
            width,
            chunks: Vec::new(),
        }
    }

    fn fixed(&mut self, line: Line<'static>) {
        if let Some(BodyChunk::Fixed(chunk)) = self.chunks.last_mut() {
            chunk.lines.push(line);
        } else {
            self.chunks.push(BodyChunk::fixed(vec![line]));
        }
    }

    fn rows(&mut self, source: BodySource) {
        if source.row_count() == 0 {
            return;
        }
        self.chunks
            .push(BodyChunk::rows(source, 0, self.width, false));
    }

    /// End the trailing chunk, so the next line or source starts its own.
    ///
    /// `fixed` appends to a trailing `Fixed` chunk, which is what keeps a run of
    /// plain lines in one chunk. That is wrong wherever a caller needs a chunk
    /// boundary to survive — a hit region addressed by chunk index, for
    /// instance: a code listing materializes as a `Fixed` chunk (it is short),
    /// so without this the separator and the whole collapsed output would join
    /// it and the code's hit region would cover the output too.
    fn break_chunk(&mut self) {
        if matches!(self.chunks.last(), Some(BodyChunk::Fixed(_))) {
            self.chunks.push(BodyChunk::fixed(Vec::new()));
        }
    }
}

/// The script a `codemode` call ran, as a highlighted, line-numbered listing.
///
/// It leads the body because the script *is* the content of the call: the value
/// and trace below are its result. The listing shows in full by default — a
/// script is one call's worth of work, and this block is the only place in the
/// transcript where it is visible at all — and collapses to
/// [`COLLAPSED_CODE_LINES`] on its own control, independently of the output.
fn push_codemode_script(body: &mut BodyBuilder, tool: &ToolBlock) {
    let Some(script) = tool.codemode_script() else {
        return;
    };
    let total = script.lines().count();
    if total == 0 {
        return;
    }
    let shown = if tool.code_expanded {
        total
    } else {
        total.min(COLLAPSED_CODE_LINES)
    };
    let head: String = script.lines().take(shown).collect::<Vec<_>>().join("\n");
    let mut lines = shuvarie_highlight::syntax::highlight_code("rhai", &head);
    let remaining = total - shown;
    if remaining > 0 {
        lines.push(Line::from(
            Span::raw(format!("▸ … +{remaining} more lines"))
                .fg(theme::text_muted())
                .italic(),
        ));
    }
    body.rows(BodySource::Code {
        lines: Rc::from(lines),
        // The hint is not a line of the script: it keeps the gutter's width but
        // carries no number.
        numbered: shown,
    });
    // The listing is its own chunk by construction: the turn renderer bounds
    // the code's click target by it, so nothing else may merge into it.
    body.break_chunk();
    body.fixed(Line::from(""));
}

/// Row text as the block paints it: tabs become spaces on the same four-column
/// stops markdown code blocks use, so a tab-indented file keeps its
/// indentation instead of losing it (a terminal paints a tab as nothing) and
/// the wrap count, measured on the row text, counts the columns the tab stands
/// for.
fn display_text(text: &str) -> String {
    shuvarie_highlight::code::expand_tabs(text)
}

/// Diff rows as the block paints them: [`display_text`] over each row's text,
/// with the partially-edited runs (byte ranges into that text) moved onto the
/// expansion.
fn display_diff(diff: &[DiffLine]) -> BodySource {
    if !diff.iter().any(|line| line.text.contains('\t')) {
        return BodySource::Diff {
            lines: Rc::from(diff),
        };
    }
    let lines: Vec<DiffLine> = diff
        .iter()
        .map(|line| {
            let (text, map) = shuvarie_highlight::code::expand_tabs_mapped(&line.text);
            let edits = line
                .edits
                .iter()
                .map(|&(start, end)| (mapped_offset(&map, start), mapped_offset(&map, end)))
                .collect();
            DiffLine {
                text,
                edits,
                ..line.clone()
            }
        })
        .collect();
    BodySource::Diff {
        lines: lines.into(),
    }
}

/// Where the byte at `offset` of the original text lands in its tab-expanded
/// form; past the end it takes the end itself.
fn mapped_offset(map: &[u32], offset: u32) -> u32 {
    map.get(offset as usize)
        .copied()
        .unwrap_or_else(|| map[map.len() - 1])
}

fn push_output_rows(tool: &ToolBlock, body: &mut BodyBuilder, is_shell: bool) -> bool {
    let (stdout_body, stderr_body): (&str, &str) = if is_shell {
        let (_, body) = split_status_line(&tool.output);
        (body, tool.stderr.as_str())
    } else {
        (tool.output.as_str(), "")
    };
    let stdout_count = stdout_body.lines().count() as u32;
    let stderr_count = stderr_body.lines().count() as u32;

    if tool.expanded {
        let mut has_output = false;
        if stdout_count > 0 {
            body.rows(BodySource::Text {
                rows: TextRows::new(display_text(stdout_body)),
                prefix: "",
                style: Style::new().fg(theme::text_dim()),
            });
            has_output = true;
        }
        if stderr_count > 0 {
            if has_output {
                body.fixed(Line::from(""));
            }
            body.rows(BodySource::Text {
                rows: TextRows::new(display_text(stderr_body)),
                prefix: "",
                style: Style::new().fg(theme::error()),
            });
            has_output = true;
        }
        return has_output;
    }

    let (display, fg) = if is_shell && stderr_count > 0 {
        (stderr_body, theme::error())
    } else {
        (stdout_body, theme::text_dim())
    };
    if tool.status == ToolStatus::Ok && hides_output_when_collapsed(&tool.name) {
        return false;
    }
    push_tail_rows(body, display, fg)
}

/// The collapsed preview: the last [`COLLAPSED_OUTPUT_LINES`] rows plus a
/// `… +N more lines` hint when rows are hidden.
fn push_tail_rows(body: &mut BodyBuilder, text: &str, fg: Color) -> bool {
    let count = text.lines().count() as u32;
    let hidden = count.saturating_sub(COLLAPSED_OUTPUT_LINES as u32);
    let mut pushed = false;
    for row in text.lines().skip(hidden as usize) {
        body.fixed(Line::from(Span::raw(display_text(row)).fg(fg)));
        pushed = true;
    }
    if hidden > 0 {
        body.fixed(Line::from(
            Span::raw(format!("… +{hidden} more lines"))
                .fg(theme::text_muted())
                .italic(),
        ));
        pushed = true;
    }
    pushed
}

/// A short human summary of the todo operation for the block header, parsed
/// from the call args: `+ "text"`, `#2 → done`, `− #1`, `+ chapter "title"`.
fn todo_op_summary(args: &Value) -> Option<String> {
    let truncate = |raw: &str| -> String { raw.chars().take(40).collect() };
    match args.get("op").and_then(Value::as_str)? {
        "add" => {
            let text = args.get("text").and_then(Value::as_str)?;
            Some(format!("+ \"{}\"", truncate(text)))
        }
        "update" => {
            let id = args.get("id").and_then(Value::as_u64)?;
            let text = args.get("text").and_then(Value::as_str);
            let status = args.get("status").and_then(Value::as_str);
            match (text, status) {
                (Some(t), Some(s)) => Some(format!("#{id} → \"{}\" → {s}", truncate(t))),
                (Some(t), None) => Some(format!("#{id} → \"{}\"", truncate(t))),
                (None, Some(s)) => Some(format!("#{id} → {s}")),
                (None, None) => Some(format!("#{id}")),
            }
        }
        "remove" => {
            let id = args.get("id").and_then(Value::as_u64)?;
            Some(format!("− #{id}"))
        }
        "new" => {
            let title = args.get("title").and_then(Value::as_str)?;
            Some(format!("+ chapter \"{}\"", truncate(title)))
        }
        "switch" => {
            let chapter = args.get("chapter").and_then(Value::as_u64)?;
            Some(format!("chapter → #{chapter}"))
        }
        "rename" => {
            let title = args.get("title").and_then(Value::as_str)?;
            Some(format!("chapter → \"{}\"", truncate(title)))
        }
        "chapters" => Some("chapters".to_string()),
        _ => None,
    }
}

fn push_todo_rows(
    body: &mut BodyBuilder,
    items: &[shuvarie_core::tools::todos::TodoItem],
    expanded: bool,
) {
    let hidden = if expanded {
        0
    } else {
        items.len().saturating_sub(COLLAPSED_OUTPUT_LINES)
    };
    for item in &items[hidden..] {
        let (marker, marker_fg, text_style) = match item.status {
            TodoStatus::Done => (
                "✓",
                theme::success(),
                Style::new()
                    .fg(theme::text_dim())
                    .add_modifier(Modifier::CROSSED_OUT),
            ),
            TodoStatus::InProgress => ("●", theme::accent(), Style::new().fg(theme::text()).bold()),
            TodoStatus::Pending => ("○", theme::text_muted(), Style::new().fg(theme::text_dim())),
        };
        body.fixed(Line::from(vec![
            Span::raw("  ").fg(theme::text_muted()),
            Span::raw(marker).fg(marker_fg).bold(),
            Span::raw(" ").fg(theme::text_muted()),
            Span::raw(item.text.clone()).style(text_style),
        ]));
    }
    if hidden > 0 {
        body.fixed(Line::from(
            Span::raw(format!("… +{hidden} more items"))
                .fg(theme::text_muted())
                .italic(),
        ));
    }
}

/// The bottom meta row of a tool block: `Elapsed 4.5s` while the call runs,
/// `Took 10.3s` once it finishes — the finished value comes from the
/// core-measured duration. Only shown for `shows_elapsed` blocks that are not
/// still queued, with the value dimmed like the label so timing never competes
/// with the block's content. A queued call has no clock, so the row appears at
/// `0.0s` when its turn comes.
fn elapsed_line(tool: &ToolBlock) -> Line<'static> {
    if tool.is_active() {
        let ms = tool
            .started_at
            .map(|started| started.elapsed().as_millis() as u64)
            .unwrap_or_default();
        Line::from(vec![
            Span::raw("  Elapsed ").fg(theme::text_muted()).italic(),
            Span::raw(format_duration_ms(ms))
                .fg(theme::text_muted())
                .italic(),
        ])
    } else {
        Line::from(vec![
            Span::raw("  Took ").fg(theme::text_muted()).italic(),
            Span::raw(format_duration_ms(tool.duration_ms))
                .fg(theme::text_muted())
                .italic(),
        ])
    }
}

/// The bottom status row of a running call blocked on something external —
/// `⠋ Waiting for LSP diagnostics…` — with its own spinner. Kept outside the
/// cached body so it animates like the header; `None` once the call is not
/// running or no longer waiting.
fn waiting_line(tool: &ToolBlock) -> Option<Line<'static>> {
    if !tool.is_running() {
        return None;
    }
    let waiting_for = tool.waiting_for.as_deref()?;
    Some(Line::from(vec![
        Span::raw("  "),
        spinner::spinner(),
        Span::raw(format!(" Waiting for {waiting_for}…"))
            .fg(theme::text_muted())
            .italic(),
    ]))
}

fn push_question_block_lines(body: &mut BodyBuilder, tool: &ToolBlock) {
    if tool.is_active() {
        body.fixed(
            Span::raw(if tool.is_waiting() {
                "  Queued..."
            } else {
                "  Asking..."
            })
            .fg(theme::text_muted())
            .italic()
            .into(),
        );
        return;
    }
    if !tool.expanded {
        return;
    }
    let questions = tool
        .args
        .is_empty()
        .then(Vec::new)
        .unwrap_or_else(|| parse_question_prompts(&tool.args));
    if tool.status == ToolStatus::Failed || questions.is_empty() {
        let first: String = tool
            .output
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(120)
            .collect();
        let note = if first.is_empty() {
            "dismissed".to_string()
        } else {
            first
        };
        body.fixed(
            Span::raw(format!("  {note}"))
                .fg(theme::text_dim())
                .italic()
                .into(),
        );
        return;
    }
    for q in &questions {
        let answer = answer_for_question(&tool.output, &q.question);
        body.fixed(Line::from(vec![
            Span::raw("  ? ").fg(theme::accent()),
            Span::raw(q.question.clone()).fg(theme::text()),
        ]));
        let (marker, fg) = if answer.is_empty() {
            ("  ⚠ ", theme::warning())
        } else {
            ("  ⇒ ", theme::success())
        };
        let shown = if answer.is_empty() {
            "unanswered".to_string()
        } else {
            answer
        };
        body.fixed(Line::from(Span::raw(format!("{marker}{shown}")).fg(fg)));
    }
}

fn push_diagnostics_lines(body: &mut BodyBuilder, env: &ChatEnv, path: &str) {
    let Some(diags) = diagnostics_for(env, path) else {
        return;
    };
    if diags.is_empty() {
        return;
    }
    body.fixed(Line::from(""));
    body.fixed(Line::from(vec![
        Span::raw("  ── diagnostics: ").fg(theme::text_muted()),
        Span::raw(path.to_string()).fg(theme::accent()),
    ]));
    for d in diags {
        let (sev_label, sev_color) = match d.severity {
            shuvarie_core::DiagnosticSeverity::Error => ("error", theme::error()),
            shuvarie_core::DiagnosticSeverity::Warning => ("warning", theme::warning()),
            shuvarie_core::DiagnosticSeverity::Information => ("info", theme::accent()),
            shuvarie_core::DiagnosticSeverity::Hint => ("hint", theme::text_dim()),
        };
        let loc = format!("{}:{}", d.line, d.col);
        let msg = d.message.chars().take(140).collect::<String>();
        body.fixed(Line::from(vec![
            Span::raw(format!("    {loc:<10} ")).fg(theme::text_muted()),
            Span::raw(format!("{sev_label:<8} ")).fg(sev_color),
            Span::raw(msg).fg(theme::text_dim()),
        ]));
    }
}

/// The diagnostics the LSP manager published for `path`.
///
/// The manager keys them by workspace-relative path, while the path a tool
/// block carries is whatever the model wrote in its argument: it may be that
/// same relative path, or one with a leading `./`, or an absolute path under
/// the workspace. Fall back to the key that names the same file so the
/// section does not silently vanish for the latter two.
fn diagnostics_for<'a>(env: &ChatEnv<'a>, path: &str) -> Option<&'a Vec<DiagnosticInfo>> {
    if let Some(diags) = env.lsp_diagnostics.get(path) {
        return Some(diags);
    }
    let trimmed = path.strip_prefix("./").unwrap_or(path);
    if let Some(diags) = env.lsp_diagnostics.get(trimmed) {
        return Some(diags);
    }
    env.lsp_diagnostics
        .iter()
        .find(|(key, _)| path.ends_with(&format!("/{key}")))
        .map(|(_, diags)| diags)
}

fn push_file_change_rows(body: &mut BodyBuilder, change: &FileChange) {
    match change {
        FileChange::Edit { path, diff, .. } => {
            body.fixed(Line::from(vec![
                Span::raw("  ── diff: ").fg(theme::text_muted()),
                Span::raw(path.clone()).fg(theme::accent()),
            ]));
            body.rows(display_diff(diff));
        }
        FileChange::Write { path, content, .. } => {
            body.fixed(Line::from(vec![
                Span::raw("  ── new file: ").fg(theme::text_muted()),
                Span::raw(path.clone()).fg(theme::accent()),
            ]));
            body.rows(BodySource::Numbered {
                rows: TextRows::new(display_text(content)),
            });
        }
        FileChange::Delete { path, .. } => {
            body.fixed(Line::from(vec![
                Span::raw("  ── deleted: ").fg(theme::text_muted()),
                Span::raw(path.clone()).fg(theme::error()),
            ]));
        }
        FileChange::Patch { files, .. } => {
            for file in files {
                match (&file.kind, &file.moved_to) {
                    (PatchFileKind::Delete, _) => {
                        body.fixed(Line::from(vec![
                            Span::raw("  ── deleted: ").fg(theme::text_muted()),
                            Span::raw(file.path.clone()).fg(theme::error()),
                        ]));
                    }
                    (PatchFileKind::Add, _) => {
                        body.fixed(Line::from(vec![
                            Span::raw("  ── new file: ").fg(theme::text_muted()),
                            Span::raw(file.path.clone()).fg(theme::accent()),
                        ]));
                        body.rows(BodySource::Numbered {
                            rows: TextRows::new(display_text(
                                file.new.as_deref().unwrap_or_default(),
                            )),
                        });
                    }
                    (PatchFileKind::Update, Some(target)) => {
                        body.fixed(Line::from(vec![
                            Span::raw("  ── moved: ").fg(theme::text_muted()),
                            Span::raw(file.path.clone()).fg(theme::accent()),
                            Span::raw(" → ").fg(theme::text_muted()),
                            Span::raw(target.clone()).fg(theme::accent()),
                        ]));
                        body.rows(display_diff(&file.diff));
                    }
                    (PatchFileKind::Update, None) => {
                        body.fixed(Line::from(vec![
                            Span::raw("  ── diff: ").fg(theme::text_muted()),
                            Span::raw(file.path.clone()).fg(theme::accent()),
                        ]));
                        body.rows(display_diff(&file.diff));
                    }
                }
            }
        }
    }
}

fn spans_width(spans: &[Span<'static>]) -> usize {
    spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// Parse the `question` tool's args JSON into question prompts (defensive:
/// returns empty when the args are malformed).
fn parse_question_prompts(args_json: &str) -> Vec<shuvarie_core::QuestionPrompt> {
    serde_json::from_str::<serde_json::Value>(args_json)
        .ok()
        .and_then(|v| serde_json::from_value(v.get("questions").cloned()?).ok())
        .unwrap_or_default()
}

/// Extract the answer recorded in the tool output for a question whose text
/// starts with `question`. Output format: `... "q"="a, b", "q2"="c"`.
fn answer_for_question(output: &str, question: &str) -> String {
    let pairs = match output.split_once(": ") {
        Some((_, rest)) => rest,
        None => return String::new(),
    };
    for pair in pairs.split("\", \"") {
        let pair = pair.trim_start_matches('"');
        if let Some((q, a)) = pair.split_once("\"=\"")
            && q == question
        {
            return a.trim_end_matches('"').to_string();
        }
    }
    String::new()
}

/// The terminal status of a tool result: `ok` succeeds; a `run_shell` call
/// whose stdout leads with a `timeout Ns:` or `interrupted: …` status line
/// was killed (shell timeout / permission interrupt) rather than failing on
/// its own merits.
fn finish_status(ok: bool, name: &str, output: &str) -> ToolStatus {
    if ok {
        return ToolStatus::Ok;
    }
    if name == "run_shell"
        && split_status_line(output)
            .0
            .is_some_and(|label| label.starts_with("timeout") || label.starts_with("interrupted"))
    {
        return ToolStatus::Killed;
    }
    ToolStatus::Failed
}

/// Split a leading shell status line (`exit N:`, `timeout Ns:`, `interrupted:
/// <reason>` or the legacy `shell exited with ...:`) off the persisted stdout
/// text, returning the normalized label and the remaining body. Text whose
/// first line does not parse as a status line — e.g. a streamed tail — is all
/// body.
fn split_status_line(text: &str) -> (Option<String>, &str) {
    let (first, rest) = match text.split_once('\n') {
        Some((first, rest)) => (first, rest),
        None => (text, ""),
    };
    let label = if let Some(n) = first
        .strip_prefix("exit ")
        .and_then(|s| s.strip_suffix(':'))
        && !n.is_empty()
        && n.chars().all(|c| c.is_ascii_digit())
    {
        Some(format!("exit {n}"))
    } else if let Some(s) = first
        .strip_prefix("timeout ")
        .and_then(|s| s.strip_suffix(':'))
    {
        s.ends_with('s').then(|| format!("timeout {s}"))
    } else if let Some(reason) = first.strip_prefix("interrupted: ") {
        (!reason.is_empty()).then(|| "interrupted".to_string())
    } else {
        first
            .strip_prefix("shell exited with ")
            .and_then(|s| s.strip_suffix(':'))
            .map(|s| s.to_string())
    };
    match label {
        Some(label) => (Some(label), rest),
        None => (None, text),
    }
}

/// The line range a `read_file` call showed: exact from the tool's footer
/// markers when present, otherwise derived from the args and output length.
fn read_file_range(args: &Value, output: &str) -> Option<(u64, u64)> {
    let start = args
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    if let Some(pos) = output.find("(Showing lines ") {
        let rest = &output[pos + "(Showing lines ".len()..];
        if let Some(end) = rest.find(" of ")
            && let Some((s, e)) = rest[..end].split_once('-')
            && let (Ok(s), Ok(e)) = (s.trim().parse::<u64>(), e.trim().parse::<u64>())
        {
            return Some((s, e));
        }
    }
    if let Some(pos) = output.find("(End of file - total ") {
        let rest = &output[pos + "(End of file - total ".len()..];
        if let Some((n, _)) = rest.split_once(' ')
            && let Ok(total) = n.parse::<u64>()
        {
            return Some((start, total.max(start)));
        }
    }
    let count = output
        .lines()
        .filter(|l| !l.starts_with('(') && !l.starts_with("use "))
        .count() as u64;
    (count > 0).then_some((start, start + count - 1))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use shuvarie_llm::{DiffLine, DiffLineKind};

    use super::*;

    fn block_text(block: &ToolBlock, env: &ChatEnv) -> String {
        block
            .view(80, env)
            .flattened()
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn body_chunks_reuse_across_spinner_frames() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("run_shell", r#"{"command":"ls"}"#.into(), None);
        let first = block.cached_body(80, &env);
        let again = block.cached_body(80, &env);
        assert!(
            Rc::ptr_eq(&first, &again),
            "unchanged state must reuse chunks"
        );

        assert!(
            block.update(ToolMessage::Output {
                stdout: "file one\nfile two".into(),
                stderr: String::new(),
            }),
            "output update must apply"
        );
        let after_output = block.cached_body(80, &env);
        assert!(!Rc::ptr_eq(&first, &after_output), "output must rebuild");

        block.toggle();
        let after_toggle = block.cached_body(80, &env);
        assert!(
            !Rc::ptr_eq(&after_output, &after_toggle),
            "toggle must rebuild"
        );

        let env2 = ChatEnv {
            rev: 1,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let after_env = block.cached_body(80, &env2);
        assert!(
            !Rc::ptr_eq(&after_toggle, &after_env),
            "env change must rebuild"
        );
    }

    #[test]
    fn est_is_cached_until_body_changes() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("run_shell", r#"{"command":"ls"}"#.into(), None);
        let est = block.est();
        assert_eq!(
            est,
            block.est(),
            "unchanged body_rev must reuse the estimate"
        );
        assert!(
            block.update(ToolMessage::Output {
                stdout: "row\n".repeat(30),
                stderr: String::new(),
            }),
            "output update must apply"
        );
        let grown = block.est();
        assert!(
            grown.tool_rows > est.tool_rows,
            "output growth must be reflected: {} -> {}",
            est.tool_rows,
            grown.tool_rows
        );
        assert_eq!(grown, block.est());
        let _ = block.view(80, &env);
    }

    /// One block of a batch that outran the scene's `tool_concurrency`: its call
    /// was announced but not started.
    fn queued_block(name: &str, args: &str) -> ToolBlock {
        ToolBlock::new(name.to_string(), args.to_string(), Some("c1".into())).queued()
    }

    /// A queued call holds a still `◇` where a running one spins: the block is in
    /// flight — no result has landed — but nothing of it has started yet.
    #[test]
    fn a_queued_block_holds_the_diamond_until_its_turn_comes() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = queued_block("run_shell", r#"{"command":"ls"}"#);
        assert!(block.is_waiting() && block.is_active() && !block.is_running());
        let text = block_text(&block, &env);
        assert!(text.starts_with("◇"), "the header waits: {text}");

        assert!(block.update(ToolMessage::Run), "the promotion applies");
        assert!(block.is_running() && !block.is_waiting());
        let text = block_text(&block, &env);
        assert!(!text.contains('◇'), "the glyph is gone: {text}");
        let glyph = text.chars().next().expect("a header glyph");
        assert!(
            ('\u{2800}'..='\u{28ff}').contains(&glyph),
            "the promoted call spins its braille spinner: {text}"
        );
        assert!(
            !block.update(ToolMessage::Run),
            "a call that already runs cannot be promoted twice"
        );
    }

    /// A result settles a call that was still queued (the events carry the call's
    /// own id, so they land whether or not its turn came), and the turn's kill cuts
    /// one that never started.
    #[test]
    fn a_queued_block_takes_its_own_result_or_kill() {
        let mut block = queued_block("read_file", r#"{"path":"src/main.rs"}"#);
        assert!(block.update(ToolMessage::Finish {
            ok: true,
            output: "one\ntwo".into(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 7,
        }));
        assert_eq!(block.status, ToolStatus::Ok);
        assert_eq!(
            block.duration_ms, 7,
            "the finished row keeps its measurement"
        );

        let mut killed = queued_block("run_shell", r#"{"command":"ls"}"#);
        assert!(killed.update(ToolMessage::Kill), "a queued call is cut too");
        assert_eq!(killed.status, ToolStatus::Killed);
        assert!(!killed.update(ToolMessage::Kill), "and only once");
    }

    /// A queued `shows_elapsed` block carries no meta row at all — the wait is not
    /// time the call spent running — and the row appears at `0.0s` when its turn
    /// comes: the clock starts with the run, not with the batch's announcement.
    #[test]
    fn a_queued_block_has_no_meta_row_until_it_runs() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = queued_block("explore_workspace", r#"{"task":"map it"}"#);
        let text = block_text(&block, &env);
        assert!(!text.contains("Queued"), "no wait row: {text}");
        assert!(!text.contains("Elapsed"), "no clock yet: {text}");
        assert_eq!(
            block.est().tool_rows,
            0,
            "the estimate reserves no meta row while queued"
        );

        block.update(ToolMessage::Run);
        let text = block_text(&block, &env);
        assert!(
            text.contains("Elapsed 0.0s"),
            "the clock starts at zero: {text}"
        );
        assert_eq!(
            block.est().tool_rows,
            1,
            "the promoted block's meta row is accounted again"
        );
    }

    /// A queued `question` block has not reached the user, so its body waits rather
    /// than claiming to ask: the promotion must rebuild the cached body.
    #[test]
    fn a_queued_question_waits_in_its_body() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = queued_block("question", r#"{"questions":[]}"#);
        assert!(block_text(&block, &env).contains("Queued..."));

        block.update(ToolMessage::Run);
        let text = block_text(&block, &env);
        assert!(text.contains("Asking..."), "{text}");
        assert!(!text.contains("Queued..."), "{text}");
    }

    fn finished_edit_block() -> ToolBlock {
        let mut block = ToolBlock::new("edit_file", r#"{"path":"src/main.rs"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: String::new(),
            stderr: String::new(),
            file_change: Some(FileChange::Edit {
                path: "src/main.rs".to_string(),
                diff: vec![
                    DiffLine {
                        kind: DiffLineKind::Remove,
                        old_line: Some(3),
                        new_line: None,
                        text: "        let value = old();\n".to_string(),
                        edits: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        old_line: None,
                        new_line: Some(3),
                        text: "        let value = new();\n".to_string(),
                        edits: Vec::new(),
                    },
                ],
                original: String::new(),
                new: String::new(),
            }),
            duration_ms: 10,
        });
        block
    }

    /// A file change streamed while the call is still running (the edit tools
    /// report the write before their LSP diagnostics wait) paints the diff on
    /// the running block, and a late duplicate after the finish is ignored.
    #[test]
    fn a_running_block_shows_a_streamed_file_change() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let change = FileChange::Edit {
            path: "src/main.rs".to_string(),
            diff: vec![DiffLine {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(1),
                text: "        let value = new();\n".to_string(),
                edits: Vec::new(),
            }],
            original: String::new(),
            new: String::new(),
        };
        let mut block = ToolBlock::new("edit_file", r#"{"path":"src/main.rs"}"#.to_string(), None);
        assert!(block.update(ToolMessage::FileChange(change.clone())));
        let text = block_text(&block, &env);
        assert!(text.contains("let value = new();"), "{text}");
        assert!(
            block.is_running(),
            "the call is still waiting on diagnostics"
        );
        assert!(
            !block.update(ToolMessage::FileChange(change)),
            "the same change again is a no-op"
        );

        block.update(ToolMessage::Finish {
            ok: true,
            output: String::new(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 10,
        });
        assert!(
            !block.update(ToolMessage::FileChange(FileChange::Edit {
                path: "src/main.rs".to_string(),
                diff: Vec::new(),
                original: String::new(),
                new: String::new(),
            })),
            "a change arriving after the finish is ignored"
        );
    }

    /// A running call blocked on something external (the language server
    /// publishing diagnostics for a file it just wrote) shows a spinner row
    /// naming the wait at the bottom of its block; the finish and the kill
    /// both clear it, and a duplicate wait is a no-op.
    #[test]
    fn a_running_block_shows_what_it_is_waiting_for() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("edit_file", r#"{"path":"src/main.rs"}"#.to_string(), None);
        assert!(
            !block_text(&block, &env).contains("Waiting for"),
            "a running call that is not blocked shows no wait row"
        );
        assert!(block.update(ToolMessage::Waiting("LSP diagnostics".into())));
        let text = block_text(&block, &env);
        assert!(text.ends_with("Waiting for LSP diagnostics…"), "{text}");
        assert!(block.is_running(), "waiting is not a status change");
        assert!(
            !block.update(ToolMessage::Waiting("LSP diagnostics".into())),
            "the same wait again is a no-op"
        );

        // A waiting call that is finished drops the row: the elapsed/taken
        // meta row is the bottom again.
        let mut finished = block;
        finished.update(ToolMessage::Finish {
            ok: true,
            output: String::new(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 10,
        });
        assert!(!block_text(&finished, &env).contains("Waiting for"));
        assert!(
            !finished.update(ToolMessage::Waiting("LSP diagnostics".into())),
            "a finish drops a straggler wait"
        );

        // A waiting call that is cut clears the row too.
        let mut cut = ToolBlock::new("edit_file", r#"{"path":"src/main.rs"}"#.to_string(), None);
        assert!(cut.update(ToolMessage::Waiting("LSP diagnostics".into())));
        assert!(cut.update(ToolMessage::Kill));
        assert!(!block_text(&cut, &env).contains("Waiting for"));
    }

    #[test]
    fn edit_diff_rows_align_and_keep_indentation() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let block = finished_edit_block();
        let width = 80u16;
        let seg = block.view(width, &env);
        assert!(!seg.trim);
        // Measure and paint at the block's outer width: the segment insets its
        // body by the block padding itself.
        let h = seg.measure(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, h as u16));
        seg.paint(buf.area, 0, 0, h, width, &mut buf);
        let rows: Vec<String> = (0..h as u16)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        let minus = rows
            .iter()
            .find(|r| r.contains("-        let value = old();"))
            .unwrap_or_else(|| panic!("minus row missing: {rows:?}"));
        let plus = rows
            .iter()
            .find(|r| r.contains("+        let value = new();"))
            .unwrap_or_else(|| panic!("plus row missing: {rows:?}"));
        assert_eq!(minus.find('-').unwrap(), plus.find('+').unwrap());
    }

    /// A tab in a block's content stands for four columns: a terminal paints a
    /// tab as nothing, so a row that kept one would lose its indentation — and
    /// the wrap count, measured on the row text, would miss its columns.
    #[test]
    fn output_tabs_render_four_wide() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("run_shell", r#"{"command":"ls"}"#.to_string(), None);
        block.update(ToolMessage::Output {
            stdout: "\tindented\nlet x\t= 1;".into(),
            stderr: String::new(),
        });
        let collapsed = block_text(&block, &env);
        assert!(collapsed.contains("    indented"), "preview: {collapsed}");

        block.toggle();
        let text = block_text(&block, &env);
        assert!(text.contains("    indented"), "expanded: {text}");
        assert!(text.contains("let x   = 1;"), "interior tab: {text}");
        assert!(!text.contains('\t'), "no raw tab survives: {text}");
    }

    /// New-file content renders as a numbered listing: a tab-indented first
    /// line keeps its four columns behind the gutter.
    #[test]
    fn new_file_content_tabs_render_four_wide() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("write_file", r#"{"path":"a.rs"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: String::new(),
            stderr: String::new(),
            file_change: Some(FileChange::Write {
                path: "a.rs".to_string(),
                content: "\tfn main() {}".to_string(),
                original: None,
            }),
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("1     fn main() {}"), "{text}");
        assert!(!text.contains('\t'), "no raw tab survives: {text}");
    }

    /// Diff rows expand their tabs too, and the partially-edited runs (byte
    /// ranges into the row's text) move onto the expansion so the emphasis
    /// still covers the run it was computed for.
    #[test]
    fn diff_row_tabs_render_four_wide() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let diff = vec![DiffLine {
            kind: DiffLineKind::Add,
            old_line: None,
            new_line: Some(1),
            text: "\tlet value = new();\n".to_string(),
            // `value` in the original row.
            edits: vec![(5, 10)],
        }];

        let BodySource::Diff { lines } = display_diff(&diff) else {
            panic!("a diff projection");
        };
        assert_eq!(lines[0].text, "    let value = new();\n");
        assert_eq!(lines[0].edits, vec![(8, 13)], "emphasis follows the tab");

        let mut block = ToolBlock::new("edit_file", r#"{"path":"a.rs"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: String::new(),
            stderr: String::new(),
            file_change: Some(FileChange::Edit {
                path: "a.rs".to_string(),
                diff,
                original: String::new(),
                new: String::new(),
            }),
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("+    let value = new();"), "{text}");
        assert!(!text.contains('\t'), "no raw tab survives: {text}");
    }

    #[test]
    fn running_block_shows_live_elapsed() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let block = ToolBlock::new("run_shell", r#"{"command":"ls"}"#.to_string(), None);
        let text = block_text(&block, &env);
        assert!(text.contains("Elapsed "), "header/body: {text}");
        assert!(!text.contains("Took "));
    }

    #[test]
    fn finished_block_shows_took_with_core_duration() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("run_shell", r#"{"command":"ls"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: "done".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 10_300,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("Took 10.3s"), "header/body: {text}");
        assert!(!text.contains("Elapsed "));
    }

    #[test]
    fn reloaded_block_shows_persisted_duration() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let block = ToolBlock::from_record(&ToolRecord {
            name: "run_shell".to_string(),
            args_json: r#"{"command":"ls"}"#.to_string(),
            output: String::new(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 1,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 65_400,
            transcript: Vec::new(),
        });
        let text = block_text(&block, &env);
        assert!(text.contains("Took 1m 05s"), "header/body: {text}");
        assert_eq!(block.est().tool_rows, 1);
    }

    #[test]
    fn reloaded_killed_record_shows_killed() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let record = ToolRecord {
            name: "run_shell".to_string(),
            args_json: r#"{"command":"sleep 30"}"#.to_string(),
            output: String::new(),
            stderr: String::new(),
            ok: false,
            killed: true,
            worker: None,
            message_id: 1,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 4_200,
            transcript: Vec::new(),
        };
        let block = ToolBlock::from_record(&record);
        assert!(!block.is_running(), "a killed record does not animate");
        let text = block_text(&block, &env);
        assert!(text.contains("⏹"), "killed marker: {text}");
        assert!(text.contains("killed"), "killed label: {text}");
        assert!(text.contains("Took 4.2s"), "killed duration: {text}");
        assert!(!text.contains("✗"), "killed is not failed: {text}");
    }

    #[test]
    fn reloaded_timeout_record_shows_killed() {
        // A timeout kill persists as a finished-but-killed run: the record is
        // not flagged, so the status comes from the shell status line.
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let record = ToolRecord {
            name: "run_shell".to_string(),
            args_json: r#"{"command":"cargo build"}"#.to_string(),
            output: "timeout 30s:\npartial".to_string(),
            stderr: String::new(),
            ok: false,
            killed: false,
            worker: None,
            message_id: 1,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 30_100,
            transcript: Vec::new(),
        };
        let block = ToolBlock::from_record(&record);
        assert!(!block.is_running());
        let text = block_text(&block, &env);
        assert!(text.contains("⏹"), "header/body: {text}");
        assert!(text.contains("timeout 30s"), "header/body: {text}");
        assert!(!text.contains("✗"), "header/body: {text}");
    }

    #[test]
    fn other_tool_blocks_omit_elapsed_row() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("grep", r#"{"pattern":"x"}"#.to_string(), None);
        assert_eq!(block.est().tool_rows, 0);
        let running = block_text(&block, &env);
        assert!(
            !running.contains("Elapsed "),
            "running header/body: {running}"
        );
        assert!(!running.contains("Took "));
        block.update(ToolMessage::Finish {
            ok: true,
            output: "match".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 10_300,
        });
        let finished = block_text(&block, &env);
        assert!(
            !finished.contains("Elapsed "),
            "finished header/body: {finished}"
        );
        assert!(!finished.contains("Took "));
    }

    #[test]
    fn worker_block_shows_elapsed_and_took() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new(
            "explore_workspace",
            r#"{"task":"find the config loader"}"#.to_string(),
            None,
        );
        assert_eq!(block.est().tool_rows, 1);
        let running = block_text(&block, &env);
        assert!(
            running.contains("Elapsed "),
            "running header/body: {running}"
        );
        block.update(ToolMessage::Finish {
            ok: true,
            output: "report".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 12_000,
        });
        let finished = block_text(&block, &env);
        assert!(
            finished.contains("Took 12.0s"),
            "finished header/body: {finished}"
        );
        assert!(!finished.contains("Elapsed "));
    }

    fn todo_output() -> String {
        "Added #3 \"update UI\"\n\nChapter 1 \"Setup\" (1/3 done)\n  #1 [x] set up schema\n  #2 [~] write migration\n  #3 [ ] update UI".to_string()
    }

    #[test]
    fn finished_todo_block_renders_status_list() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new(
            "todo",
            r#"{"op":"add","text":"update UI"}"#.to_string(),
            None,
        );
        block.update(ToolMessage::Finish {
            ok: true,
            output: todo_output(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 120,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("todo + \"update UI\""), "header/body: {text}");
        assert!(text.contains("1/3 done"), "header/body: {text}");
        assert!(text.contains("✓ set up schema"), "header/body: {text}");
        assert!(text.contains("● write migration"), "header/body: {text}");
        assert!(text.contains("○ update UI"), "header/body: {text}");
        assert!(
            !text.contains("Chapter 1"),
            "raw output rows leaked: {text}"
        );
        assert!(!text.contains("Added #3"), "model summary leaked: {text}");
    }

    #[test]
    fn reloaded_todo_block_renders_from_persisted_output() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let block = ToolBlock::from_record(&ToolRecord {
            name: "todo".to_string(),
            args_json: r#"{"op":"list"}"#.to_string(),
            output: "Chapter 1 \"Setup\" (1/3 done)\n  #1 [x] set up schema\n  #2 [~] write migration\n  #3 [ ] update UI".to_string(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 1,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 90,
        transcript: Vec::new(),
    });
        let text = block_text(&block, &env);
        assert!(text.contains("✓ set up schema"), "header/body: {text}");
        assert!(text.contains("● write migration"), "header/body: {text}");
        assert!(text.contains("○ update UI"), "header/body: {text}");
        assert!(text.contains("1/3 done"), "header/body: {text}");
    }

    #[test]
    fn todo_header_summarizes_the_chapter_ops() {
        let summary = |json: &str| todo_op_summary(&serde_json::from_str(json).unwrap());
        assert_eq!(
            summary(r#"{"op":"new","title":"Auth refactor"}"#).as_deref(),
            Some("+ chapter \"Auth refactor\"")
        );
        assert_eq!(
            summary(r#"{"op":"switch","chapter":2}"#).as_deref(),
            Some("chapter → #2")
        );
        assert_eq!(
            summary(r#"{"op":"rename","title":"Phase two"}"#).as_deref(),
            Some("chapter → \"Phase two\"")
        );
        assert_eq!(summary(r#"{"op":"chapters"}"#).as_deref(), Some("chapters"));
        assert_eq!(summary(r#"{"op":"list"}"#), None);
    }

    #[test]
    fn failed_todo_call_falls_back_to_output_rows() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new(
            "todo",
            r#"{"op":"update","id":9,"status":"done"}"#.to_string(),
            None,
        );
        block.update(ToolMessage::Finish {
            ok: false,
            output: "unknown todo id 9".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("unknown todo id 9"), "header/body: {text}");
    }

    #[test]
    fn collapsed_read_file_hides_successful_output() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("read_file", r#"{"path":"src/main.rs"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: "fn main() {}\nfn second() {}\nfn third() {}\nfn fourth() {}".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(
            text.contains("read_file src/main.rs"),
            "header/body: {text}"
        );
        assert!(text.contains("· lines 1–4"), "header/body: {text}");
        assert!(!text.contains("fn main()"), "output leaked: {text}");
        assert!(!text.contains("more lines"), "hint leaked: {text}");
        assert_eq!(block.est().tool_rows, 0);
    }

    #[test]
    fn write_and_edit_headers_show_only_path() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        for (name, path) in [
            ("write_file", "gen.rs"),
            ("edit_file", "src/main.rs"),
            ("delete_file", "old.txt"),
        ] {
            let mut block = ToolBlock::new(
                name,
                format!(r#"{{"path":"{path}","extra":"ignore me"}}"#),
                None,
            );
            block.update(ToolMessage::Finish {
                ok: true,
                output: String::new(),
                stderr: String::new(),
                file_change: None,
                duration_ms: 5,
            });
            let text = block_text(&block, &env);
            assert!(
                text.contains(&format!("{name} {path}")),
                "header/body: {text}"
            );
            assert!(!text.contains("extra"), "raw args leaked: {text}");
        }
    }

    #[test]
    fn apply_patch_header_shows_name_only() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new(
            "apply_patch",
            r#"{"patch":"*** Begin Patch\n*** Add File: new.txt\n+hi\n*** End Patch"}"#.to_string(),
            None,
        );
        block.update(ToolMessage::Finish {
            ok: true,
            output: String::new(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("apply_patch"), "header/body: {text}");
        assert!(!text.contains("Begin Patch"), "raw args leaked: {text}");
    }

    #[test]
    fn read_file_toggle_reveals_output() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("read_file", r#"{"path":"src/main.rs"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: "fn main() {}\nfn second() {}".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        block.toggle();
        let text = block_text(&block, &env);
        assert!(text.contains("fn main() {}"), "header/body: {text}");
        assert_eq!(block.est().tool_rows, 2);
    }

    #[test]
    fn collapsed_list_dir_hides_successful_output() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("list_dir", r#"{"path":"crates"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: "core/\nllm/\nmain.rs".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("list_dir"), "header/body: {text}");
        assert!(!text.contains("core/"), "output leaked: {text}");
        assert!(!text.contains("more lines"), "hint leaked: {text}");
        assert_eq!(block.est().tool_rows, 0);
    }

    #[test]
    fn collapsed_skill_hides_successful_output() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("skill", r#"{"skill":"tokio"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: "# Tokio\nYou are an expert in async runtime internals.".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("skill tokio"), "header/body: {text}");
        assert!(!text.contains("expert"), "output leaked: {text}");
        assert!(!text.contains("more lines"), "hint leaked: {text}");
        assert_eq!(block.est().tool_rows, 0);
        block.toggle();
        let text = block_text(&block, &env);
        assert!(text.contains("expert"), "toggled body: {text}");
    }

    #[test]
    fn failed_read_file_keeps_error_visible() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("read_file", r#"{"path":"src/main.rs"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: false,
            output: "'src/main.rs' is a directory, not a file".to_string(),
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("is a directory"), "header/body: {text}");
    }

    fn big_output(count: usize) -> String {
        (0..count)
            .map(|i| {
                if i % 9 == 0 {
                    format!("out {i}: a long tail that will certainly wrap past the pane edge {i}")
                } else {
                    format!("out {i}: payload {i} with filler text")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn finished_block(name: &str, args: &str, output: String) -> ToolBlock {
        let mut block = ToolBlock::new(name, args.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output,
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        block
    }

    /// A finished `run_shell` call running a `lines`-line command, with no
    /// output: the block's rows are then the header's title alone (plus the
    /// elapsed meta row), so header accounting reads straight off the estimate.
    fn shell_block_with_command_lines(lines: usize) -> ToolBlock {
        let command = (1..=lines)
            .map(|i| format!("echo step{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        finished_block(
            "run_shell",
            &serde_json::json!({ "command": command }).to_string(),
            String::new(),
        )
    }

    /// A file edit's diagnostics section is found whatever shape the tool's
    /// `path` argument had: the manager keys them by workspace-relative path,
    /// while the block carries the model's own string (which may be `./`-prefixed
    /// or absolute).
    #[test]
    fn file_edit_diagnostics_match_a_relabelled_path() {
        use shuvarie_core::{DiagnosticInfo, DiagnosticSeverity};

        let mut diags = BTreeMap::new();
        diags.insert(
            "src/a.rs".to_string(),
            vec![DiagnosticInfo {
                line: 3,
                col: 5,
                end_line: 3,
                end_col: 6,
                severity: DiagnosticSeverity::Error,
                source: None,
                code: None,
                message: "cannot find value `x`".to_string(),
            }],
        );
        let env = test_env(&diags);
        let edit_block = |path: &str| {
            let mut block = ToolBlock::new("edit_file", format!(r#"{{"path":"{path}"}}"#), None);
            block.update(ToolMessage::Finish {
                ok: true,
                output: String::new(),
                stderr: String::new(),
                file_change: Some(FileChange::Edit {
                    path: path.to_string(),
                    diff: Vec::new(),
                    original: String::new(),
                    new: String::new(),
                }),
                duration_ms: 5,
            });
            block
        };

        for path in ["src/a.rs", "./src/a.rs", "/ws/src/a.rs"] {
            let text = block_text(&edit_block(path), &env);
            assert!(
                text.contains("── diagnostics: "),
                "missing section for {path}: {text}"
            );
            assert!(
                text.contains("3:5") && text.contains("error") && text.contains("cannot find"),
                "missing diagnostic row for {path}: {text}"
            );
        }

        let other = block_text(&edit_block("src/b.rs"), &env);
        assert!(
            !other.contains("diagnostics:"),
            "a file with no published diagnostics shows no section: {other}"
        );
    }

    /// A view context over `diags`, with the shared media store: the shape
    /// every block test in this module builds by hand.
    fn test_env(diags: &BTreeMap<String, Vec<shuvarie_core::DiagnosticInfo>>) -> ChatEnv<'_> {
        ChatEnv {
            rev: 0,
            lsp_diagnostics: diags,
            media: crate::tui::session::media::shared_test_store(),
        }
    }

    #[test]
    fn shell_title_feeds_command_lines_onto_their_own_rows() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let block = shell_block_with_command_lines(3);
        let text = block_text(&block, &env);
        assert!(text.contains("$ echo step1"), "first line: {text}");
        assert!(
            text.contains("\n    echo step2") && text.contains("\n    echo step3"),
            "continuation lines align under the command: {text}"
        );
        assert!(!text.contains("more lines"), "nothing hidden: {text}");
        assert!(!block.title_collapsible(), "three lines stay a plain title");
        assert_eq!(block.view(80, &env).chunk_rows(0, 80), 3);
        // The elapsed meta row plus the two title rows past the one every
        // header is counted for (`tool_count`, outside `tool_rows`).
        assert_eq!(block.est().tool_rows, 1 + 2);
    }

    #[test]
    fn long_shell_title_collapses_at_the_cap_and_expands_on_its_own_control() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let mut block = shell_block_with_command_lines(14);
        assert!(block.title_collapsible());

        let collapsed = block_text(&block, &env);
        assert!(collapsed.contains("$ echo step1"), "header: {collapsed}");
        assert!(
            collapsed.contains("    echo step10"),
            "last shown row: {collapsed}"
        );
        assert!(
            !collapsed.contains("echo step11"),
            "rows past the cap hidden: {collapsed}"
        );
        assert!(
            collapsed.contains("▸ … +4 more lines"),
            "collapse hint: {collapsed}"
        );
        assert_eq!(block.view(80, &env).chunk_rows(0, 80), 11);
        // elapsed meta row + the ten title rows the estimate adds past the one
        // every header is counted for (the hint row is the eleventh).
        assert_eq!(block.est().tool_rows, 1 + 10);

        block.toggle_title();
        let expanded = block_text(&block, &env);
        assert!(expanded.contains("    echo step14"), "tail: {expanded}");
        assert!(!expanded.contains("more lines"), "no hint: {expanded}");
        assert_eq!(block.view(80, &env).chunk_rows(0, 80), 14);
        assert_eq!(block.est().tool_rows, 1 + 13);
        assert!(
            !block.is_expanded(),
            "the title's control leaves the body collapsed"
        );
    }

    #[test]
    fn title_and_body_expansion_are_independent() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let mut block = shell_block_with_command_lines(14);
        block.toggle();
        assert!(block.is_expanded() && !block.is_title_expanded());
        assert!(block_text(&block, &env).contains("▸ … +4 more lines"));

        block.toggle_title();
        block.toggle();
        assert!(!block.is_expanded(), "body collapsed again");
        assert!(block.is_title_expanded(), "title stays expanded");
        assert!(block_text(&block, &env).contains("    echo step12"));
    }

    /// A finished `codemode` call running a `lines`-line script, with no output.
    fn codemode_block_with_script_lines(lines: usize) -> ToolBlock {
        let script = (1..=lines)
            .map(|i| format!("let v{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        finished_block(
            "codemode",
            &serde_json::json!({ "script": script }).to_string(),
            String::new(),
        )
    }

    /// A script is a program, so it is listed as one: line numbers, and the
    /// script's own text rather than the JSON argument that carried it.

    #[test]
    fn codemode_lists_the_script_as_numbered_code() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let block = codemode_block_with_script_lines(3);
        let text = block_text(&block, &env);
        assert!(!text.contains("script\":"), "no raw JSON args: {text}");
        assert!(text.contains("codemode · 3 lines"), "header: {text}");
        assert!(
            text.contains("       1 let v1 = 1;") && text.contains("       3 let v3 = 3;"),
            "each row is numbered: {text}"
        );
        assert!(!text.contains("more lines"), "nothing hidden: {text}");
        // The script is the body's own chunk, so its rows are exactly the
        // script's lines — the separator and the output follow in the next one.
        assert_eq!(block.view(80, &env).chunk_rows(1, 80), 3);
    }

    /// Highlighting is the point of the listing: without a `rhai` grammar every
    /// row renders in one color, which looks the same as plain text.
    #[test]
    fn codemode_paints_the_script_with_syntax_colors() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let script = "// count the files\nlet files = tools::glob(#{ pattern: \"src/**/*.rs\" });\nfiles.len";
        let block = finished_block(
            "codemode",
            &serde_json::json!({ "script": script }).to_string(),
            String::new(),
        );
        let segment = block.view(80, &env);
        let mut colors: Vec<String> = segment
            .flattened()
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| format!("{:?}", span.style.fg)))
            .collect();
        colors.sort();
        colors.dedup();
        assert!(
            colors.len() >= 3,
            "a comment, a keyword and a string should not share one color: {colors:?}"
        );
    }

    #[test]
    fn dbg_chunks() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let mut block = codemode_block_with_script_lines(14);
        block.toggle_code();
        let seg = block.view(80, &env);
        for i in 0..seg.chunks.len() {
            println!("chunk {i}: {} rows", seg.chunk_rows(i, 80));
        }
        println!("est {}", block.est().tool_rows);
        println!("{}", block_text(&block, &env));
    }

    /// The code and the output are two axes with opposite defaults: the script
    /// is what ran, so it is shown whole; the result is what came back, so it
    /// waits to be asked for.
    #[test]
    fn code_starts_expanded_while_output_starts_collapsed() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let script = (1..=14)
            .map(|i| format!("let v{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let output = (1..=20)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let block = finished_block(
            "codemode",
            &serde_json::json!({ "script": script }).to_string(),
            output,
        );

        assert!(block.is_code_expanded(), "the script is shown whole");
        assert!(!block.is_expanded(), "the output previews");
        let text = block_text(&block, &env);
        assert!(
            text.contains("      14 let v14 = 14;"),
            "every script row: {text}"
        );
        assert!(
            text.contains("… +15 more lines"),
            "the output previews: {text}"
        );
    }

    /// Collapsing the code shows at most ten rows plus its own hint, and leaves
    /// the output exactly where the reader left it.
    #[test]
    fn collapsing_the_code_shows_ten_rows_and_its_own_hint() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let mut block = codemode_block_with_script_lines(14);
        assert!(block.code_collapsible(), "14 rows is past the cap");
        assert!(!block.is_expanded(), "the output starts collapsed");

        block.toggle_code();
        assert!(!block.is_code_expanded());
        assert!(!block.is_expanded(), "the output was not touched");

        let text = block_text(&block, &env);
        assert!(text.contains("       1 let v1 = 1;"), "{text}");
        assert!(text.contains("      10 let v10 = 10;"), "{text}");
        assert!(!text.contains("let v11 = 11;"), "past the cap: {text}");
        assert!(text.contains("▸ … +4 more lines"), "code hint: {text}");
        assert!(
            !text.contains("      11"),
            "the hint carries no line number: {text}"
        );
        // Ten numbered rows plus the hint row (unnumbered, gutter-aligned).
        // The listing is its own chunk, so the separator below it is not
        // counted here — that separation is what keeps the output's click
        // target out of the code's.
        assert_eq!(block.view(80, &env).chunk_rows(1, 80), 11);
        assert_eq!(block.est().tool_rows, 12);

        block.toggle_code();
        assert!(block.is_code_expanded());
        assert_eq!(block.view(80, &env).chunk_rows(1, 80), 14);
        assert_eq!(block.est().tool_rows, 15);
    }

    /// Each axis moves on its own: expanding the output does not expand the
    /// code, and collapsing the code does not collapse the output.
    #[test]
    fn the_code_and_the_output_collapse_independently() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let script = (1..=14)
            .map(|i| format!("let v{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let output = (1..=20)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut block = finished_block(
            "codemode",
            &serde_json::json!({ "script": script }).to_string(),
            output,
        );

        // Collapse the code first: the output keeps previewing.
        block.toggle_code();
        let text = block_text(&block, &env);
        assert!(!text.contains("let v11 = 11;"), "code stays short: {text}");
        assert!(text.contains("… +15 more lines"), "output preview: {text}");

        // Expanding the output leaves the code collapsed.
        block.toggle();
        assert!(block.is_expanded() && !block.is_code_expanded());
        let text = block_text(&block, &env);
        assert!(text.contains("row 1"), "output full: {text}");
        assert!(!text.contains("let v11 = 11;"), "code still short: {text}");
        assert!(text.contains("▸ … +4 more lines"), "code hint: {text}");
    }

    /// A script at or under the cap has nothing to hide, so it carries no
    /// control and the click falls through to the output.
    #[test]
    fn a_short_script_carries_no_code_control() {
        let block = codemode_block_with_script_lines(10);
        assert!(!block.code_collapsible(), "ten rows fit the cap");
        assert!(codemode_block_with_script_lines(11).code_collapsible());
    }

    /// A script cut mid-flight has no result body to say how it ended, so the
    /// header carries the `killed` meta itself.
    #[test]
    fn a_killed_codemode_block_says_killed() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let script = "let a = 1;\nlet b = 2;";
        let mut block = ToolBlock::new(
            "codemode",
            serde_json::json!({ "script": script }).to_string(),
            None,
        );
        assert!(
            !block_text(&block, &env).contains("killed"),
            "a running script is not killed yet"
        );

        assert!(block.update(ToolMessage::Kill));
        let text = block_text(&block, &env);
        assert!(text.contains("killed"), "status meta: {text}");
        assert!(text.contains("       2 let b = 2;"), "listing kept: {text}");
    }

    #[test]
    fn reloaded_long_shell_title_collapses_like_a_live_one() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let command = (1..=12)
            .map(|i| format!("echo step{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let block = ToolBlock::from_record(&ToolRecord {
            name: "run_shell".to_string(),
            args_json: serde_json::json!({ "command": command }).to_string(),
            output: String::new(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 1,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 40,
            transcript: Vec::new(),
        });
        assert!(block.title_collapsible());
        let text = block_text(&block, &env);
        assert!(text.contains("    echo step10"), "header: {text}");
        assert!(text.contains("▸ … +2 more lines"), "hint: {text}");
        assert!(!text.contains("echo step11"));
    }

    #[test]
    fn other_tool_titles_stay_single_row() {
        let diags = BTreeMap::new();
        let env = test_env(&diags);
        let block = finished_block("read_file", r#"{"path":"src/main.rs"}"#, String::new());
        assert!(!block.title_collapsible());
        assert_eq!(block.view(80, &env).chunk_rows(0, 80), 1);
    }

    #[test]
    fn expanded_big_output_renders_sliced_and_matches_materialized() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = finished_block("grep", r#"{"pattern":"x"}"#, big_output(300));
        block.toggle();
        let width = 80u16;
        let seg = block.view(width, &env);
        assert_eq!(block.est().tool_rows, 300);
        let count_width = width.saturating_sub(2 * BLOCK_PADDING.0);
        assert!(matches!(
            seg.chunks.as_slice(),
            [BodyChunk::Fixed(_), BodyChunk::Sliced(_)]
        ));
        let materialized_lines: Vec<Line<'static>> = big_output(300)
            .lines()
            .map(|row| Line::from(Span::raw(row.to_string()).fg(theme::text_dim())))
            .collect();
        let materialized = Segment::materialized(
            block
                .header_lines(count_width as usize)
                .into_iter()
                .chain(materialized_lines)
                .collect(),
            Some(theme::success_bg()),
            BLOCK_PADDING,
            false,
        );
        assert_eq!(seg.measure(width), materialized.measure(width));
        let full = crate::tui::session::segment::tests::full_render(&materialized, width);
        crate::tui::session::segment::tests::assert_windows_match(
            &seg,
            width,
            &full,
            &[0, 13, 60, 155, 299, u32::from(full.area().height) - 1],
        );
    }

    #[test]
    fn collapsed_big_output_stays_cheap_and_windows_correctly() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let block = finished_block("grep", r#"{"pattern":"x"}"#, big_output(300));
        let width = 80u16;
        let seg = block.view(width, &env);
        assert!(
            !seg.chunks
                .iter()
                .any(|chunk| matches!(chunk, BodyChunk::Sliced(_))),
            "collapsed preview must stay materialized"
        );
        let text = block_text(&block, &env);
        assert!(text.contains("out 299:"), "tail: {text}");
        assert!(text.contains("… +295 more lines"), "hint: {text}");
        assert_eq!(block.est().tool_rows, collapsed_rows(300));
    }

    #[test]
    fn big_write_content_renders_windowed() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let content: String = (0..200)
            .map(|i| format!("fn generated_{i}() {{}}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut block = ToolBlock::new("write_file", r#"{"path":"gen.rs"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: String::new(),
            stderr: String::new(),
            file_change: Some(FileChange::Write {
                path: "gen.rs".to_string(),
                content,
                original: None,
            }),
            duration_ms: 5,
        });
        let width = 80u16;
        let seg = block.view(width, &env);
        assert!(
            seg.chunks
                .iter()
                .any(|chunk| matches!(chunk, BodyChunk::Sliced(_))),
            "200-row write content must render sliced"
        );
        let text = block_text(&block, &env);
        assert!(text.contains("fn generated_199() {}"), "tail: {text}");
        assert_eq!(block.est().tool_rows, 1 + 200);
        let full = crate::tui::session::segment::tests::full_render(&seg, width);
        crate::tui::session::segment::tests::assert_windows_match(
            &seg,
            width,
            &full,
            &[0, 7, 90, 190, u32::from(full.area().height) - 1],
        );
    }

    #[test]
    fn delete_file_change_renders_deleted_marker() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("delete_file", r#"{"path":"old.txt"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: "deleted old.txt".to_string(),
            stderr: String::new(),
            file_change: Some(FileChange::Delete {
                path: "old.txt".to_string(),
                original: Some("gone".to_string()),
            }),
            duration_ms: 5,
        });
        let text = block_text(&block, &env);
        assert!(text.contains("delete_file old.txt"), "header/body: {text}");
        assert!(text.contains("── deleted: old.txt"), "body: {text}");
        assert!(!text.contains("gone"), "original content leaked: {text}");
        assert_eq!(block.est().tool_rows, 2);
    }

    #[test]
    fn big_diff_renders_windowed() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let diff = (0..200)
            .map(|i| DiffLine {
                kind: if i % 2 == 0 {
                    DiffLineKind::Remove
                } else {
                    DiffLineKind::Add
                },
                old_line: (i % 2 == 0).then_some(i as u64),
                new_line: (i % 2 == 1).then_some(i as u64),
                text: format!("        let value_{i} = compute({i});"),
                edits: Vec::new(),
            })
            .collect();
        let mut block = ToolBlock::new("edit_file", r#"{"path":"a.rs"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: true,
            output: String::new(),
            stderr: String::new(),
            file_change: Some(FileChange::Edit {
                path: "a.rs".to_string(),
                diff,
                original: String::new(),
                new: String::new(),
            }),
            duration_ms: 5,
        });
        let width = 80u16;
        let seg = block.view(width, &env);
        assert!(
            seg.chunks
                .iter()
                .any(|chunk| matches!(chunk, BodyChunk::Sliced(_))),
            "200-row diff must render sliced"
        );
        let full = crate::tui::session::segment::tests::full_render(&seg, width);
        crate::tui::session::segment::tests::assert_windows_match(
            &seg,
            width,
            &full,
            &[0, 5, 70, 150, 199, u32::from(full.area().height) - 1],
        );
    }

    #[test]
    fn expanded_shell_output_keeps_gap_and_stderr_order() {
        let env = ChatEnv {
            rev: 0,
            lsp_diagnostics: &BTreeMap::new(),
            media: crate::tui::session::media::shared_test_store(),
        };
        let mut block = ToolBlock::new("run_shell", r#"{"command":"ls"}"#.to_string(), None);
        block.update(ToolMessage::Finish {
            ok: false,
            output: "exit 1:\n".to_string() + big_output(300).as_str(),
            stderr: "boom".to_string(),
            file_change: None,
            duration_ms: 5,
        });
        block.toggle();
        let width = 80u16;
        let seg = block.view(width, &env);
        let text = block_text(&block, &env);
        let stdout_pos = text.find("out 0:").expect("stdout rows");
        let gap = text.find("\n\n").expect("blank gap");
        let boom = text.find("boom").expect("stderr row");
        assert!(stdout_pos < gap && gap < boom, "order: {text}");
        let full = crate::tui::session::segment::tests::full_render(&seg, width);
        crate::tui::session::segment::tests::assert_windows_match(
            &seg,
            width,
            &full,
            &[0, 300, u32::from(full.area().height) - 1],
        );
    }
}
