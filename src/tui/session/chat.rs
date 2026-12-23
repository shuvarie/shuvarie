use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use ratatui::prelude::*;
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};
use ratatui_image::FontSize;
use serde_json::Value;
use shuvarie_core::tool_record::ToolRecord;
use shuvarie_core::{DiagnosticInfo, Role};
use shuvarie_db::{ReasoningSegment, StoredScroll, TextSegment};
use shuvarie_llm::{AttachmentKind, FileChange, ShellStreams};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::blocks::{
    Block, BlockMessage, ChatEnv, ContextBlock, MediaBlock, ReasoningBlock, SteeredPrompt,
    SubagentBlock, SubagentMessage, SubagentStatus, SystemText, TextBlock, ToolBlock, ToolMessage,
    UserPrompt,
};
use super::media::{CHIP_ROWS, MediaBytes, MediaStore, MediaWrite};
use super::segment::{BlockAddr, HitKind, ResolvedRow, Segment, slice_visual, visual_row_text};
use super::virtualizer::{TurnData, TurnEst, TurnFlags, locate, paint_turn};
use super::{FOCUS_BAR, MouseKind};
use crate::tui::theme;

/// Selection column bounds of one wrapped row.
type WrapBounds = (Option<u16>, Option<u16>);

/// Chat scrollbar glyphs: a thin bar one column wide — a dimmed hairline
/// track under a heavier thumb — with no arrow endcaps, so the gutter reads
/// as quiet chrome like the rest of the frame.
const BAR_TRACK: &str = "│";
const BAR_THUMB: &str = "┃";

/// How long the scrollbar lingers after the last scroll interaction before it
/// fades out of the gutter. The gutter column stays reserved either way, so
/// fading never re-wraps the history.
const BAR_IDLE: Duration = Duration::from_secs(2);

/// Rows a mouse-wheel event scrolls the history. One row per event: on a
/// touchscreen or trackpad the terminal reports a wheel event per line of
/// finger travel, so the usual three-row step makes the history outrun the
/// finger instead of tracking it.
const WHEEL_ROWS: u32 = 1;

/// Auto-repeat while a track press is held: the first repeat waits this long
/// (so a plain click pages exactly once), then the page repeats at this
/// interval until the button is released or the view reaches the end.
const BAR_REPEAT_DELAY: Duration = Duration::from_millis(400);
const BAR_REPEAT_INTERVAL: Duration = Duration::from_millis(80);

/// The bar's gutter: the last column of the history pane, when the content
/// overflows the viewport and there are at least two rows to lay a track and a
/// thumb on. `None` when there is nothing to scroll, which is also when the
/// column stays bare chrome.
fn bar_area(area: Rect, total: u32) -> Option<Rect> {
    let viewport = u32::from(area.height);
    (area.height >= 2 && total > viewport).then(|| Rect {
        x: area.right().saturating_sub(1),
        y: area.top(),
        width: 1,
        height: area.height,
    })
}

/// Rounded integer division, the rounding the scrollbar widget places its
/// thumb with.
fn round_div(n: u64, d: u64) -> u64 {
    (n + d / 2) / d
}

/// The thumb's rows on a track of `track` rows: `(start, len)`. This is the
/// arithmetic [`bar_state`] feeds the widget, so the painted thumb and the
/// drag hit test address the same rows.
fn thumb_span(track: u32, viewport: u32, total: u32, offset: u32) -> (u32, u32) {
    let track = u64::from(track);
    let viewport = u64::from(viewport);
    let total = u64::from(total);
    let offset = u64::from(offset);
    let len = round_div(viewport * track, total).clamp(1, track);
    let start = round_div(offset * track, total).clamp(0, track - len);
    (start as u32, len as u32)
}

/// The scroll offset that puts the thumb's top at `start`: the inverse of
/// [`thumb_span`], exact at both ends, so dragging to the bottom lands on the
/// last row and re-engages the bottom-follow.
fn offset_for_thumb_start(start: u32, track: u32, viewport: u32, total: u32) -> u32 {
    let max_scroll = total.saturating_sub(viewport);
    let travel = track.saturating_sub(thumb_span(track, viewport, total, 0).1);
    if travel == 0 {
        return 0;
    }
    let n = u64::from(start.min(travel)) * u64::from(max_scroll);
    round_div(n, u64::from(travel)) as u32
}

/// The chat scrollbar widget: thin, one column wide, in the active palette.
fn chat_scrollbar() -> Scrollbar<'static> {
    Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(Some(BAR_TRACK))
        .thumb_symbol(BAR_THUMB)
        .track_style(Style::new().fg(theme::text_muted()))
        .thumb_style(Style::new().fg(theme::accent()))
}

/// The state [`chat_scrollbar`] paints from. `content_length` is one past the
/// last scroll offset — the widget positions its thumb over that range — so
/// its divisor (`max_position + viewport`) collapses to `total`, which is
/// exactly what [`thumb_span`] divides by.
fn bar_state(viewport: u32, total: u32, offset: u32) -> ScrollbarState {
    ScrollbarState::new(total.saturating_sub(viewport) as usize + 1)
        .position(offset as usize)
        .viewport_content_length(viewport as usize)
}

/// One logical source row under the selection: which turn/segment/source
/// row it came from, the wrapped rows it covers with their selection column
/// bounds, and the resolved handle for extraction.
struct CopyGroup {
    key: (usize, usize, u32),
    wraps: Vec<(u32, WrapBounds)>,
    resolved: ResolvedRow,
}

/// Drop selection column bounds that touch a row's text edges: a selection
/// starting at the text's first column or ending past its last column still
/// copies the whole logical row cleanly.
fn normalize_cols(
    resolved: &ResolvedRow,
    from: Option<u16>,
    to: Option<u16>,
) -> (Option<u16>, Option<u16>) {
    let end = resolved.pad_x.saturating_add(resolved.text_width);
    (
        from.filter(|c| *c > resolved.pad_x),
        to.filter(|c| *c < end),
    )
}

impl CopyGroup {
    fn flush(self, out: &mut Vec<Option<String>>) {
        let total = self.resolved.wrap_total as usize;
        let full = self.wraps.len() == total
            && self.wraps.iter().enumerate().all(|(i, (w, bounds))| {
                *w as usize == i && bounds.0.is_none() && bounds.1.is_none()
            });
        if full {
            out.push(Some(self.resolved.copy_text()));
            return;
        }
        let line = self.resolved.line();
        for (w, (from, to)) in &self.wraps {
            let text = visual_row_text(&line, self.resolved.text_width, self.resolved.trim, *w);
            let text = if from.is_some() || to.is_some() {
                let a = from.map_or(0, |c| usize::from(c.saturating_sub(self.resolved.pad_x)));
                let b = to.map_or(usize::MAX, |c| {
                    usize::from(c.saturating_sub(self.resolved.pad_x))
                });
                slice_visual(&text, a, b)
            } else {
                text
            };
            out.push(Some(text));
        }
    }
}

/// Selection columns of one content row: boundary rows span from the
/// selection's content column, interior rows the full content width.
fn sel_columns(
    turn: usize,
    row: u32,
    start: &SelPos,
    end: &SelPos,
    content_width: u16,
) -> (u16, u16) {
    let from = (turn == start.turn && start.row == row).then_some(start.col);
    let to = (turn == end.turn && end.row == row).then_some(end.col);
    let x0 = from.map_or(0, |c| c.min(content_width));
    let x1 = to.map_or(content_width, |c| c.min(content_width));
    (x0, x1)
}

/// Paint a highlight background over content-space `[x0, x1)` of one row,
/// translated into screen space, extending a boundary by one cell when a wide
/// glyph straddles it.
fn tint_row(
    buf: &mut Buffer,
    clip: Rect,
    content_width: u16,
    y: u16,
    mut x0: u16,
    mut x1: u16,
    bg: Color,
) {
    let right = clip.x.saturating_add(content_width);
    x0 = clip.x.saturating_add(x0.min(content_width));
    x1 = clip.x.saturating_add(x1.min(content_width));
    if x0 >= x1 {
        return;
    }
    if x0 > clip.x && buf[(x0 - 1, y)].symbol().width() == 2 {
        x0 -= 1;
    }
    if x1 < right && buf[(x1 - 1, y)].symbol().width() == 2 {
        x1 += 1;
    }
    for x in x0..x1 {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_bg(bg);
        }
    }
}

/// Tint the needle's occurrences in one wrapped row of a segment. Resolves
/// the row back to its painted text, finds non-overlapping matches, maps them
/// to content columns, and tints them. Returns the number of matches tinted
/// (0 on padding rows and empty rows).
fn tint_search_row(
    seg: &Segment,
    row_in_seg: u32,
    content_width: u16,
    clip: Rect,
    screen_y: u16,
    buf: &mut Buffer,
    needle: &str,
) -> usize {
    let Some(resolved) = seg.locate_row(row_in_seg, content_width) else {
        return 0;
    };
    let line = resolved.line();
    let text = visual_row_text(
        &line,
        resolved.text_width,
        resolved.trim,
        resolved.wrap_index,
    );
    let bg = theme::search_match();
    let mut count = 0;
    for (start_col, end_col) in match_columns(&text, needle) {
        let x0 = resolved.pad_x.saturating_add(start_col);
        let x1 = resolved.pad_x.saturating_add(end_col);
        if x0 < x1 {
            tint_row(buf, clip, content_width, screen_y, x0, x1, bg);
            count += 1;
        }
    }
    count
}

/// Non-overlapping display-column ranges of every `needle` occurrence in a
/// painted row: `[(start_col, end_col)]` in display cells.
fn match_columns(text: &str, needle: &str) -> Vec<(u16, u16)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let needle_w = UnicodeWidthStr::width(needle) as u16;
    let mut hits = Vec::new();
    let mut bytes = 0usize;
    let mut col = 0u16;
    while bytes < text.len() {
        if text[bytes..].starts_with(needle) {
            hits.push((col, col.saturating_add(needle_w)));
            for _ in 0..needle.chars().count() {
                let (c, w) = advance(text, bytes);
                bytes = w;
                col += c;
            }
        } else {
            let (c, w) = advance(text, bytes);
            bytes = w;
            col += c;
        }
    }
    hits
}

/// Advance one char: returns its display width and the byte offset after it.
fn advance(text: &str, bytes: usize) -> (u16, usize) {
    let c = text[bytes..].chars().next().unwrap_or('\0');
    (c.width().unwrap_or(0) as u16, bytes + c.len_utf8().max(1))
}

/// The block a tool event lands on: the last in `blocks` that `is_match`
/// accepts, preferring one whose call is executing over one still queued for a
/// concurrency slot — an event that could be either (a shell chunk resolved to
/// an ambiguous call) belongs to the call that produced it, and only a running
/// call has output.
fn find_tool_block(blocks: &mut [Block], is_match: impl Fn(&Block) -> bool) -> Option<&mut Block> {
    if let Some(index) = blocks
        .iter()
        .rposition(|block| block.tool_is_running() && is_match(block))
    {
        return blocks.get_mut(index);
    }
    let index = blocks.iter().rposition(is_match)?;
    blocks.get_mut(index)
}

pub enum ChatMessage {
    BeginUserTurn {
        content: String,
        attachments: Vec<shuvarie_llm::Attachment>,
    },
    /// Configure how images render (the terminal's font cell in pixels;
    /// `None` = derive a 1:2 guess). Sent at startup.
    ImageConfig {
        cell_size: Option<(u16, u16)>,
        protocol: Option<shuvarie_core::ImageProtocol>,
    },
    TokenReceived {
        content: String,
    },
    ReasoningReceived {
        content: String,
    },
    ContextLoaded {
        paths: Vec<String>,
    },
    ToolStarted {
        name: String,
        args: Value,
        /// The subagent spawn the call happened inside (`None` for the main
        /// agent's own calls): a subagent's inner tool calls land in its own
        /// chat, never in the main one.
        parent: Option<String>,
        call_id: Option<String>,
        /// The call is queued behind its batch's tool-concurrency limit: the
        /// block opens in the waiting state (a still `◇` instead of the
        /// spinner) and starts animating on the [`ChatMessage::ToolRunning`]
        /// that follows once a slot frees.
        waiting: bool,
    },
    /// A queued call's turn came: rig freed a concurrency slot for it and it is
    /// running now. Resolves to its block by call id (the name fallback for
    /// events without one) and only moves a block that was waiting. A
    /// `subagent` call names its spawn block instead of a tool block.
    ToolRunning {
        name: String,
        parent: Option<String>,
        call_id: Option<String>,
    },
    ToolFinished {
        name: String,
        ok: bool,
        output: String,
        parent: Option<String>,
        file_change: Option<FileChange>,
        streams: Option<ShellStreams>,
        duration_ms: u64,
        call_id: Option<String>,
    },
    ToolOutput {
        tool: String,
        parent: Option<String>,
        /// The call id the core resolved for this streamed chunk (the shell
        /// call it was produced by); `None` when ambiguous, in which case the
        /// name fallback routes it.
        call_id: Option<String>,
        stdout: String,
        stderr: String,
    },
    /// A file change a still-running tool made: its diff shows while the call
    /// may still be waiting on the language server for diagnostics. The later
    /// [`ChatMessage::ToolFinished`] carries the same change again.
    ToolFileChange {
        tool: String,
        parent: Option<String>,
        call_id: Option<String>,
        file_change: FileChange,
    },
    /// A still-running tool is blocked waiting on something external (e.g.
    /// `LSP diagnostics`): its block shows what it is waiting for at the
    /// bottom until the call finishes.
    ToolWaiting {
        tool: String,
        parent: Option<String>,
        call_id: Option<String>,
        waiting_for: String,
    },
    /// A `subagent` spawn opened: the main chat shows its block; its inner
    /// activity (text, reasoning, tool calls) carries the spawn's call id as
    /// its `parent`.
    SubagentStarted {
        instruction: String,
        call_id: Option<String>,
        /// The spawn is queued behind the batch's concurrency limit, like a
        /// queued tool call: the block opens in the waiting state.
        waiting: bool,
    },
    /// The spawn answered: `ok` with the report the main agent's model gets as
    /// the tool result.
    SubagentFinished {
        ok: bool,
        duration_ms: u64,
        call_id: Option<String>,
    },
    /// A fragment of one spawn's own reply text, for the drawer's inner chat.
    SubagentText {
        parent: String,
        text: String,
    },
    /// A fragment of one spawn's own reasoning.
    SubagentReasoning {
        parent: String,
        text: String,
    },
    /// Open the drawer on the subagent block at this address (Ctrl+O with the
    /// block focused).
    OpenSubagent {
        addr: BlockAddr,
    },
    /// Scroll the subagent drawer, or close it.
    Drawer(DrawerMove),
    StreamDone,
    /// The turn's display metadata (model, scene, wall-clock duration), which
    /// the core sends just before the turn's terminal event: it lands on the
    /// in-flight turn so the committed reply renders its footer.
    TurnMeta {
        meta: shuvarie_core::MessageMeta,
    },
    StreamError {
        error: String,
    },
    StreamCancelled,
    /// A retryable failure cut the attempt before the turn committed: the tool
    /// calls that were still running (or queued) belonged to the cut attempt —
    /// the retried request re-issues what it still needs, and the finished
    /// reply keeps only the calls that returned — so the live turn drops their
    /// blocks instead of keeping dead spinners in a reply that ends up looking
    /// uninterrupted.
    AttemptCut,
    Load {
        session: shuvarie_core::Session,
    },
    Forked {
        session: shuvarie_core::Session,
    },
    Reset,
    LspDiagnostics {
        path: String,
        diagnostics: Vec<DiagnosticInfo>,
    },
    /// The active theme palette changed (theme picker preview, a picker or
    /// `/theme` apply, or a restore): cached turn renders carry resolved
    /// theme colors, so they must rebuild with the new palette.
    /// Received media arrived from core: one entry per requested hash with
    /// its bytes, or `None` when the store cannot serve it (an evicted or
    /// pruned blob). Affected turns invalidate their caches and re-render
    /// with the real images on the next frame.
    MediaArrived {
        items: Vec<(String, Option<MediaBytes>)>,
    },
    ThemeChanged,
    ScrollUp,
    ScrollDown,
    /// Emacs `C-v`: move the viewport half a screen toward the end of the
    /// history (the text scrolls up).
    ScrollHalfPageDown,
    /// Emacs `M-v`: move the viewport half a screen back toward the start
    /// (the text scrolls down).
    ScrollHalfPageUp,
    /// Page one screen toward the end of the history.
    ScrollPageDown,
    /// Page one screen back toward the start of the history.
    ScrollPageUp,
    /// Left-button mouse activity at a terminal cell inside the history
    /// pane: down starts a selection, drag extends it, up finalizes — or
    /// toggles the block under a click (movement under the drag slop).
    Mouse {
        kind: super::MouseKind,
        column: u16,
        row: u16,
    },
    Wheel {
        up: bool,
        column: u16,
        row: u16,
    },
    ToggleLastTool,
    /// A prompt was queued (steered) while the agent works.
    SteeredQueued {
        content: String,
    },
    /// The first queued prompt was dispatched as a new user turn.
    SteeredDispatched,
    /// The most recently queued prompt was recalled into the input area.
    SteeredRecalled,
    /// The queue was wiped by a session-level transition.
    SteeredCleared,
    /// The render loop's spinner wake: the turns that can hold animated
    /// blocks — the in-flight turn and a committed turn with a late
    /// still-running `ToolFinished` straggler — repaint their spinner-bearing
    /// segments in place without invalidating their caches.
    SpinnerUpdate,
    /// The render loop's scrollbar wake: repeat a held track press, or repaint
    /// the idle fade.
    ScrollbarTick,
    /// Cancel an in-flight scrollbar grab or held track press (the release
    /// landed outside the history pane or an overlay swallowed it).
    ScrollbarCancel,
    /// The pointer is at a terminal cell (a motion report, or the location of
    /// a press, drag, release or wheel event): the scrollbar reveals itself
    /// while the pointer sits over its gutter.
    Pointer {
        column: u16,
        row: u16,
    },
}

/// Which way a held track press pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarPage {
    Up,
    Down,
}

/// A held track press: the direction it pages and when the next repeat is due.
#[derive(Debug, Clone, Copy)]
struct BarHold {
    dir: BarPage,
    next: Instant,
}

/// Viewport-relative scroll position. `sticky_bottom` tracks the streaming
/// follow state: pinned to the bottom while true, released by any upward
/// scroll and re-engaged when scrolling back down to the last row. `anchor`
/// is the content-space position the last frame held the viewport top at
/// (re-derived from `offset` every frame); it is what gets persisted for a
/// session. `pending_anchor` holds a restored anchor awaiting its first
/// frame, where it resolves into an `offset`. `bar_touched` is when the
/// scrollbar last reacted to the user — the bar shows for [`BAR_IDLE`] after
/// — and `bar_grab` is an in-flight thumb drag: the row inside the thumb the
/// pointer grabbed it at, so the thumb keeps its grip instead of jumping
/// under the cursor. `bar_hold` is a track press being held: it pages once on
/// the press and then repeats until release.
#[derive(Debug, Default, Clone, Copy)]
struct Scroll {
    offset: u32,
    sticky_bottom: bool,
    anchor: Option<(usize, u32)>,
    pending_anchor: Option<(usize, u32)>,
    bar_touched: Option<Instant>,
    bar_grab: Option<u32>,
    bar_hold: Option<BarHold>,
}

impl Scroll {
    /// Note a user scroll: the bar shows, and stays showing for [`BAR_IDLE`].
    fn touch(&mut self) {
        self.bar_touched = Some(Instant::now());
    }

    /// Whether scroll activity still keeps the bar on screen: while the thumb
    /// is held or a track press is repeating, and until [`BAR_IDLE`] has
    /// passed since the last scroll.
    fn bar_awake(&self) -> bool {
        self.bar_grab.is_some()
            || self.bar_hold.is_some()
            || self.bar_touched.is_some_and(|at| at.elapsed() < BAR_IDLE)
    }

    /// Page one screen toward `dir`, returning whether the view moved. The
    /// page overlaps the previous one by one row so the line the click landed
    /// past is still visible, and it clamps at both ends of the content.
    fn page(&mut self, dir: BarPage, viewport: u32, total: u32) -> bool {
        let before = self.offset;
        let page = viewport.saturating_sub(1).max(1);
        let max_scroll = total.saturating_sub(viewport);
        match dir {
            BarPage::Up => {
                self.offset = self.offset.saturating_sub(page);
                self.sticky_bottom = false;
            }
            BarPage::Down => {
                self.offset = self.offset.saturating_add(page).min(max_scroll);
                self.sticky_bottom = self.offset >= max_scroll;
            }
        }
        self.offset != before
    }
}

/// How [`Chat::apply_session`] seeds the viewport scroll: restore the
/// persisted position (session load) or keep the current viewport (forks —
/// the live sticky flag and content anchor carry over: the retained path
/// prefix is unchanged, so the anchor still names the same content, and an
/// anchor beyond the shortened tail clamps to the bottom on the next paint).
enum ScrollInit {
    Restore,
    Keep,
}

/// A selection endpoint in content space: turn index (same space as
/// [`BlockAddr::turn`]), the wrapped row within that turn, and the column
/// within the content width. Anchored, so it survives scrolling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SelPos {
    turn: usize,
    row: u32,
    col: u16,
}

/// A drag selection: the fixed anchor and the moving head.
#[derive(Debug, Clone, Copy)]
struct SelRange {
    anchor: SelPos,
    head: SelPos,
}

/// Movement under this many cells (rows + columns) counts as a click, not a
/// drag, and toggles the block under the cursor on mouse-up.
const CLICK_SLOP: u32 = 3;

/// Clicks within this window at the same cell escalate: double selects the
/// word, triple the whole logical row.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(500);

impl SelRange {
    /// The endpoints ordered ascending; `None` for a collapsed (zero-width)
    /// selection.
    fn ordered(&self) -> Option<(SelPos, SelPos)> {
        let (a, b) = if (self.anchor.turn, self.anchor.row, self.anchor.col)
            <= (self.head.turn, self.head.row, self.head.col)
        {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        };
        let collapsed = a.turn == b.turn && a.row == b.row && a.col >= b.col;
        (!collapsed).then_some((a, b))
    }

    /// Drag distance in content cells: rows plus columns; a cross-turn head
    /// is always a drag.
    fn drag_distance(&self) -> u32 {
        if self.anchor.turn != self.head.turn {
            return u32::MAX;
        }
        self.anchor
            .row
            .abs_diff(self.head.row)
            .saturating_add(u32::from(self.anchor.col.abs_diff(self.head.col)))
    }
}

/// The chat history pane: committed turns (lazily materialized TEA block
/// lists backed by the stored session), the in-flight streaming turn, and the
/// windowed scroll engine. Only turns intersecting the viewport (plus an
/// overscan band) render their segments; far-away turns are evicted back to
/// estimated lazy slots so long sessions scroll without full-content
/// rebuilds. Scroll position and the scrollbar derive from mixed exact and
/// estimated row heights.
/// Which of a tool block's collapse axes a toggle addresses. The body (output),
/// a multi-line title, and a code listing each collapse on their own.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Axis {
    Body,
    Title,
    Code,
}

/// How the subagent drawer's viewport moves (or closes). The drawer is a
/// modal right-hand overlay showing one subagent spawn's inner chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerMove {
    Up,
    Down,
    WheelUp,
    WheelDown,
    HalfUp,
    HalfDown,
    PageUp,
    PageDown,
    Top,
    Bottom,
    Close,
    /// Swallow the key: the drawer is open and the key does nothing here.
    Swallow,
}

/// The open subagent drawer: which block it shows and where its viewport is.
#[derive(Debug, Clone, Copy)]
struct DrawerState {
    target: BlockAddr,
    offset: u32,
    /// Follow the bottom while the inner chat streams; released by scrolling
    /// up and re-engaged at the bottom again.
    sticky_bottom: bool,
}

pub struct Chat {
    turns: RefCell<Vec<TurnData>>,
    in_flight: RefCell<Option<TurnData>>,
    /// Queued (steered) prompts waiting to take over at the agent's next
    /// completed action (tool call, thinking, or text segment). Rendered as
    /// pseudo-turns pinned after the in-flight turn.
    steered: RefCell<Vec<TurnData>>,
    streaming: bool,
    interrupted: bool,
    lsp_diagnostics: BTreeMap<String, Vec<DiagnosticInfo>>,
    stored: Option<shuvarie_core::Session>,
    stored_len: usize,
    scroll: RefCell<Scroll>,
    width: Cell<u16>,
    /// The history pane's painted height in rows, set by the last `view`. The
    /// half-page scrolls measure against it; a scroll arriving before the
    /// first frame falls back to a single row.
    viewport: Cell<u32>,
    /// The history pane's painted content height in rows, set by the last
    /// `view`: the bar's geometry (and so its mouse hit test) measures against
    /// it between frames.
    total_height: Cell<u32>,
    env_rev: u64,
    /// Blocks the user left with their body rows expanded, addressed by
    /// `(turn, block)`: re-applied when an evicted turn re-materializes, so
    /// expansion survives scrolling far away.
    toggled: BTreeSet<(usize, usize)>,
    /// The same for tool titles expanded past the collapse cap (a multi-line
    /// `run_shell` command): a title expands independently of its body.
    title_toggled: BTreeSet<(usize, usize)>,
    /// The same for code listings past the collapse cap: a `codemode` script
    /// collapses independently of the output below it. A listing is expanded by
    /// default, so absence here means "expanded" — the set records the blocks a
    /// reader collapsed.
    code_collapsed: BTreeSet<(usize, usize)>,
    /// Live drag selection in content space; survives scrolling.
    selection: RefCell<Option<SelRange>>,
    /// A mouse button is down inside the history pane.
    dragging: Cell<bool>,
    /// Last click for double/triple-click escalation: position, time, count.
    last_click: RefCell<Option<(SelPos, Instant, u8)>>,
    /// Set when mouse-up finalized a non-empty selection, for the
    /// copy-on-select hook the session consumes.
    pending_copy: Cell<bool>,
    history_rect: Cell<Rect>,
    /// The last pointer cell the terminal reported (motion, or the cell of a
    /// mouse event). The scrollbar shows while this sits over the bar's
    /// gutter; `None` on terminals that send no motion reports, where the bar
    /// is scroll-activity only.
    pointer: Cell<Option<(u16, u16)>>,
    /// The live chat-search needle (`None` = no highlight). Kept outside the
    /// turn caches so per-keystroke updates never invalidate a render cache;
    /// the tint pass applies it to the painted frame instead.
    search: RefCell<Option<String>>,
    /// Match tints painted in the last frame's visible window, reported to
    /// the search tooltip.
    pub(crate) search_matches: Cell<usize>,
    /// Received attachment media for image blocks (LRU-capped). Paint reads
    /// it through a shared `ChatEnv` borrow; all mutation (inserts, render
    /// entries, write queues) happens in update arms and the loop's
    /// between-frames pass, through plain `&mut`.
    media: MediaStore,
    /// Image shas materialized turns need that core has not shipped yet.
    /// Drained by the session screen into a `LoadMedia` effect after every
    /// chat update.
    pending_media: RefCell<BTreeSet<String>>,
    /// A media click waiting for the session to drain: the turn index and
    /// the image slot — opens the media viewer at that image.
    pending_media_open: Cell<Option<(usize, u16)>>,
    /// Set by a click on a chat block so the session can shift keyboard focus
    /// to the block the click landed on.
    pending_focus: Cell<Option<BlockAddr>>,
    /// The open subagent drawer (the right-hand window showing one spawn's
    /// inner chat), if any.
    drawer: RefCell<Option<DrawerState>>,
    /// The drawer body's painted height and content height (set by the last
    /// `view_drawer`), so its scroll keys measure against the real geometry.
    drawer_viewport: Cell<u32>,
    drawer_total: Cell<u32>,
}

impl Chat {
    /// Between-frames media writes (kitty transmissions) queued by render
    /// entries — the render loop delivers them past the cell diff.
    pub(crate) fn take_media_writes(&mut self) -> Vec<MediaWrite> {
        self.media.take_writes()
    }

    /// Delete sequences for every kitty image the pane transmitted — the
    /// shutdown hop empties the terminal's image cache.
    pub(crate) fn take_kitty_delete_writes(&mut self) -> Vec<Vec<u8>> {
        self.media.take_kitty_deletes()
    }

    /// The between-frames executor pass for pane media: render entries for
    /// every materialized turn's images at the frame's stored content width
    /// (set by the last `view`). Paint is pure and reads the entries; this
    /// runs where `&mut` is legitimately held. `self.width == 0` means no
    /// frame has painted yet — the first frame paints chips, and this fills
    /// from the second on.
    pub(crate) fn ensure_media_renders(&mut self) {
        let width = self.width.get();
        if width == 0 {
            return;
        }
        let mut shas = Vec::new();
        {
            let turns = self.turns.borrow();
            for turn in turns.iter() {
                if let Some(blocks) = turn.blocks.as_deref() {
                    Self::collect_media_shas(blocks, &mut shas);
                }
            }
        }
        if let Some(turn) = self.in_flight.borrow().as_ref()
            && let Some(blocks) = turn.blocks.as_deref()
        {
            Self::collect_media_shas(blocks, &mut shas);
        }
        {
            let steered = self.steered.borrow();
            for turn in steered.iter() {
                if let Some(blocks) = turn.blocks.as_deref() {
                    Self::collect_media_shas(blocks, &mut shas);
                }
            }
        }
        for sha in shas {
            self.media.ensure_pane(&sha, width);
        }
    }

    pub fn new() -> Self {
        Self {
            turns: RefCell::new(Vec::new()),
            in_flight: RefCell::new(None),
            steered: RefCell::new(Vec::new()),
            streaming: false,
            interrupted: false,
            lsp_diagnostics: BTreeMap::new(),
            stored: None,
            stored_len: 0,
            scroll: RefCell::new(Scroll {
                sticky_bottom: true,
                // The bar is up for the first paint, then fades on its own.
                bar_touched: Some(Instant::now()),
                ..Scroll::default()
            }),
            width: Cell::new(0),
            viewport: Cell::new(0),
            total_height: Cell::new(0),
            env_rev: 0,
            toggled: BTreeSet::new(),
            title_toggled: BTreeSet::new(),
            code_collapsed: BTreeSet::new(),
            selection: RefCell::new(None),
            dragging: Cell::new(false),
            last_click: RefCell::new(None),
            pending_copy: Cell::new(false),
            history_rect: Cell::new(Rect::default()),
            pointer: Cell::new(None),
            search: RefCell::new(None),
            search_matches: Cell::new(0),
            media: MediaStore::new(FontSize::new(8, 16)),
            pending_media: RefCell::new(BTreeSet::new()),
            pending_media_open: Cell::new(None),
            pending_focus: Cell::new(None),
            drawer: RefCell::new(None),
            drawer_viewport: Cell::new(0),
            drawer_total: Cell::new(0),
        }
    }

    /// Set the live search needle (`None` or empty clears the highlight).
    pub(crate) fn set_search(&self, needle: Option<String>) {
        *self.search.borrow_mut() = needle.filter(|text| !text.is_empty());
        self.search_matches.set(0);
    }

    /// The live search needle, for tests.
    #[cfg(test)]
    pub(crate) fn search_needle(&self) -> Option<String> {
        self.search.borrow().clone()
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Whether any steered prompts are queued (drives the recall help hint).
    pub fn has_steered(&self) -> bool {
        !self.steered.borrow().is_empty()
    }

    pub fn has_messages(&self) -> bool {
        !self.turns.borrow().is_empty()
    }

    /// Whether the chat holds any image attachment (the `/images` command's
    /// availability and the footer hint).
    pub fn has_images(&self) -> bool {
        !self.image_scan().is_empty()
    }

    /// Whether the visible history contains at least one user prompt: title
    /// generation (the `gen-title` command) needs an existing prompt to work
    /// from.
    pub fn has_user_turn(&self) -> bool {
        self.turns.borrow().iter().any(|t| t.role == Role::User)
    }

    /// Whether any tool block is still animating: live blocks in the
    /// in-flight turn or a straggler in the last committed turn. Only those
    /// turns can hold running blocks — committed turns are built from
    /// in-flight data or stored records, neither of which animates.
    pub fn has_running_tool_blocks(&self) -> bool {
        self.in_flight
            .borrow()
            .as_ref()
            .is_some_and(Self::turn_has_running_tool)
            || self
                .turns
                .borrow()
                .last()
                .is_some_and(Self::turn_has_running_tool)
    }

    fn turn_has_running_tool(turn: &TurnData) -> bool {
        turn.blocks
            .as_deref()
            .is_some_and(|blocks| blocks.iter().any(|block| block.tool_is_running()))
    }

    /// The rows a half-page scroll moves: half the last painted viewport,
    /// floored at one row so a scroll before the first frame still moves.
    fn half_page(&self) -> u32 {
        (self.viewport.get() / 2).max(1)
    }

    /// The rows a full-page scroll moves: the last painted viewport minus one
    /// row of overlap, floored at one.
    fn page(&self) -> u32 {
        self.viewport.get().saturating_sub(1).max(1)
    }

    /// Scroll the history one mouse-wheel event's worth toward the start
    /// (`up`) or the end. The caller hit-tests the pointer: this moves the
    /// viewport unconditionally.
    pub fn wheel(&mut self, up: bool) {
        let mut scroll = self.scroll.borrow_mut();
        if up {
            scroll.offset = scroll.offset.saturating_sub(WHEEL_ROWS);
            scroll.sticky_bottom = false;
        } else {
            scroll.offset = scroll.offset.saturating_add(WHEEL_ROWS);
        }
        scroll.touch();
    }

    pub fn update(&mut self, msg: ChatMessage) {
        match msg {
            ChatMessage::BeginUserTurn {
                content,
                attachments,
            } => {
                if self.in_flight.borrow().is_some() {
                    self.clear_selection_from(self.turns.borrow().len());
                }
                let mut blocks = vec![Block::User(UserPrompt::new(content))];
                if let Some(media_block) = MediaBlock::new(attachments.clone()) {
                    blocks.push(Block::Media(Box::new(media_block)));
                }
                let mut turn = TurnData::new(Role::User);
                turn.set_blocks(blocks, false);
                self.turns.borrow_mut().push(turn);
                self.request_media(
                    attachments
                        .iter()
                        .filter(|a| a.kind == AttachmentKind::Image)
                        .map(|a| a.sha256.as_str()),
                );
            }
            ChatMessage::MediaArrived { items } => {
                let mut arrived: Vec<String> = Vec::new();
                for (sha256, bytes) in items {
                    if self.media.has(&sha256) {
                        continue;
                    }
                    if let Some(bytes) = bytes {
                        self.media.insert(sha256.clone(), bytes.0.to_vec());
                    }
                    arrived.push(sha256);
                }
                self.refresh_turns_with_media(&arrived);
            }
            ChatMessage::ImageConfig {
                cell_size,
                protocol,
            } => {
                let cell = cell_size.map(|(width, height)| FontSize::new(width, height));
                if let Some(cell) = cell {
                    self.media.set_cell_size(cell);
                }
                if let Some(protocol) = protocol {
                    self.media.set_protocol(protocol);
                }
            }
            ChatMessage::TokenReceived { content } => {
                self.streaming = true;
                let mut in_flight = self.in_flight.borrow_mut();
                let turn = in_flight.get_or_insert_with(|| TurnData::new(Role::Assistant));
                turn.append_text(content);
            }
            ChatMessage::ReasoningReceived { content } => {
                self.streaming = true;
                let mut in_flight = self.in_flight.borrow_mut();
                let turn = in_flight.get_or_insert_with(|| TurnData::new(Role::Assistant));
                turn.append_reasoning(content);
            }
            ChatMessage::ContextLoaded { paths } => {
                self.streaming = true;
                let mut in_flight = self.in_flight.borrow_mut();
                let turn = in_flight.get_or_insert_with(|| TurnData::new(Role::Assistant));
                turn.push_block(Block::Context(ContextBlock::new(paths)));
            }
            ChatMessage::ToolStarted {
                name,
                args,
                parent,
                call_id,
                waiting,
            } => {
                if let Some(parent) = parent {
                    // A subagent's own tool call: it lands in that spawn's
                    // inner chat, never in the main one.
                    self.with_subagent(&parent, |subagent| {
                        subagent.update(SubagentMessage::ToolStarted {
                            name: name.clone(),
                            args: args.to_string(),
                            call_id: call_id.clone(),
                            waiting,
                        })
                    });
                    return;
                }
                self.streaming = true;
                let mut in_flight = self.in_flight.borrow_mut();
                let turn = in_flight.get_or_insert_with(|| TurnData::new(Role::Assistant));
                let block = ToolBlock::new(name, args.to_string(), call_id);
                turn.push_block(Block::Tool(Box::new(if waiting {
                    block.queued()
                } else {
                    block
                })));
            }
            ChatMessage::ToolRunning {
                name,
                parent,
                call_id,
            } => {
                if let Some(parent) = parent {
                    let applied = self.with_subagent(&parent, |subagent| {
                        subagent.update(SubagentMessage::ToolRunning {
                            name: name.clone(),
                            call_id: call_id.clone(),
                        })
                    });
                    if applied {
                        self.touch_in_flight();
                    }
                    return;
                }
                if name == shuvarie_llm::SUBAGENT_TOOL_NAME {
                    // A queued spawn's turn came: its block leaves the waiting
                    // state.
                    let call_id = call_id.clone().unwrap_or_default();
                    let applied = self
                        .with_subagent(&call_id, |subagent| subagent.update(SubagentMessage::Run));
                    if applied {
                        self.touch_in_flight();
                    }
                    return;
                }
                let promoted = self.with_running_tool(&name, call_id.as_deref(), |block| {
                    block.update(BlockMessage::Tool(ToolMessage::Run))
                });
                if promoted {
                    self.touch_in_flight();
                }
            }
            ChatMessage::ToolFinished {
                name,
                ok,
                output,
                parent,
                file_change,
                streams,
                duration_ms,
                call_id,
            } => {
                let (display_output, display_stderr) = match streams {
                    Some(streams) => (streams.stdout, streams.stderr),
                    None => (output, String::new()),
                };
                if let Some(parent) = parent {
                    let applied = self.with_subagent(&parent, |subagent| {
                        subagent.update(SubagentMessage::ToolFinished {
                            name: name.clone(),
                            ok,
                            output: display_output.clone(),
                            stderr: display_stderr.clone(),
                            file_change: file_change.clone(),
                            duration_ms,
                            call_id: call_id.clone(),
                        })
                    });
                    if applied {
                        self.touch_in_flight();
                    }
                    return;
                }
                self.with_running_tool(&name, call_id.as_deref(), |block| {
                    block.update(BlockMessage::Tool(ToolMessage::Finish {
                        ok,
                        output: display_output,
                        stderr: display_stderr,
                        file_change,
                        duration_ms,
                    }))
                });
                self.touch_in_flight();
            }
            ChatMessage::ToolOutput {
                tool,
                parent,
                call_id,
                stdout,
                stderr,
            } => {
                if let Some(parent) = parent {
                    let applied = self.with_subagent(&parent, |subagent| {
                        subagent.update(SubagentMessage::ToolOutput {
                            tool: tool.clone(),
                            call_id: call_id.clone(),
                            stdout: stdout.clone(),
                            stderr: stderr.clone(),
                        })
                    });
                    if applied {
                        self.touch_in_flight();
                    }
                    return;
                }
                let updated = self.with_running_tool(&tool, call_id.as_deref(), |block| {
                    block.update(BlockMessage::Tool(ToolMessage::Output { stdout, stderr }))
                });
                if updated {
                    self.touch_in_flight();
                }
            }
            ChatMessage::ToolFileChange {
                tool,
                parent,
                call_id,
                file_change,
            } => {
                if let Some(parent) = parent {
                    let applied = self.with_subagent(&parent, |subagent| {
                        subagent.update(SubagentMessage::ToolFileChange {
                            tool: tool.clone(),
                            call_id: call_id.clone(),
                            file_change: file_change.clone(),
                        })
                    });
                    if applied {
                        self.touch_in_flight();
                    }
                    return;
                }
                let updated = self.with_running_tool(&tool, call_id.as_deref(), |block| {
                    block.update(BlockMessage::Tool(ToolMessage::FileChange(file_change)))
                });
                if updated {
                    self.touch_in_flight();
                }
            }
            ChatMessage::ToolWaiting {
                tool,
                parent,
                call_id,
                waiting_for,
            } => {
                if let Some(parent) = parent {
                    let applied = self.with_subagent(&parent, |subagent| {
                        subagent.update(SubagentMessage::ToolWaiting {
                            tool: tool.clone(),
                            call_id: call_id.clone(),
                            waiting_for: waiting_for.clone(),
                        })
                    });
                    if applied {
                        self.touch_in_flight();
                    }
                    return;
                }
                let updated = self.with_running_tool(&tool, call_id.as_deref(), |block| {
                    block.update(BlockMessage::Tool(ToolMessage::Waiting(waiting_for)))
                });
                if updated {
                    self.touch_in_flight();
                }
            }
            ChatMessage::SubagentStarted {
                instruction,
                call_id,
                waiting,
            } => {
                self.streaming = true;
                let mut in_flight = self.in_flight.borrow_mut();
                let turn = in_flight.get_or_insert_with(|| TurnData::new(Role::Assistant));
                turn.push_block(Block::Subagent(Box::new(SubagentBlock::new(
                    instruction,
                    call_id.unwrap_or_default(),
                    waiting,
                ))));
            }
            ChatMessage::SubagentFinished {
                ok,
                duration_ms,
                call_id,
            } => {
                let call_id = call_id.unwrap_or_default();
                self.with_subagent(&call_id, |subagent| {
                    subagent.update(SubagentMessage::Finish { ok, duration_ms })
                });
                self.touch_in_flight();
            }
            ChatMessage::SubagentText { parent, text } => {
                let applied = self.with_subagent(&parent, |subagent| {
                    subagent.update(SubagentMessage::Text(text.clone()))
                });
                if applied {
                    self.touch_in_flight();
                }
            }
            ChatMessage::SubagentReasoning { parent, text } => {
                let applied = self.with_subagent(&parent, |subagent| {
                    subagent.update(SubagentMessage::Reasoning(text.clone()))
                });
                if applied {
                    self.touch_in_flight();
                }
            }
            ChatMessage::OpenSubagent { addr } => {
                // A focused subagent block opens its drawer; Ctrl+O on any
                // other block falls back to the newest subagent (or the last
                // tool block's body).
                if self.block_is_subagent(addr) {
                    self.open_drawer(addr);
                } else {
                    self.toggle_last_tool();
                }
            }
            ChatMessage::Drawer(mv) => self.drawer_move(mv),
            ChatMessage::TurnMeta { meta } => {
                if let Some(turn) = self.in_flight.borrow_mut().as_mut() {
                    turn.set_meta(Some(meta));
                }
            }
            ChatMessage::StreamDone => self.commit_done(),
            ChatMessage::StreamError { .. } | ChatMessage::StreamCancelled => {
                self.commit_interrupted()
            }
            ChatMessage::AttemptCut => {
                if let Some(turn) = self.in_flight.borrow_mut().as_mut() {
                    turn.drop_cut_tools();
                }
            }
            ChatMessage::Load { session } => self.apply_session(session, ScrollInit::Restore),
            ChatMessage::Forked { session } => self.apply_session(session, ScrollInit::Keep),
            ChatMessage::Reset => {
                *self.turns.borrow_mut() = Vec::new();
                *self.in_flight.borrow_mut() = None;
                self.steered.borrow_mut().clear();
                self.stored = None;
                self.stored_len = 0;
                self.streaming = false;
                self.interrupted = false;
                self.toggled.clear();
                self.title_toggled.clear();
                self.code_collapsed.clear();
                self.clear_selection();
                self.close_drawer();
                let mut scroll = self.scroll.borrow_mut();
                scroll.offset = 0;
                scroll.sticky_bottom = true;
                scroll.pending_anchor = None;
                scroll.anchor = None;
                scroll.bar_grab = None;
                scroll.bar_hold = None;
            }
            ChatMessage::LspDiagnostics { path, diagnostics } => {
                if diagnostics.is_empty() {
                    self.lsp_diagnostics.remove(&path);
                } else {
                    self.lsp_diagnostics.insert(path, diagnostics);
                }
                self.env_rev += 1;
            }
            ChatMessage::ThemeChanged => {
                // Every cached turn render (block headers, diff decorations,
                // dimmed rows) carries resolved theme colors, so like a width
                // change drop all caches to force a re-render. The rev bump
                // additionally re-keys the block-level caches — tool headers
                // are cached by `(width, env_rev, body_rev)` — so they rebuild
                // too even though they live outside the turn cache.
                self.env_rev += 1;
                for turn in self.turns.borrow_mut().iter_mut() {
                    turn.cache = None;
                }
                for turn in self.steered.borrow_mut().iter_mut() {
                    turn.cache = None;
                }
                if let Some(turn) = self.in_flight.borrow_mut().as_mut() {
                    turn.cache = None;
                }
            }
            ChatMessage::ScrollUp => {
                let mut scroll = self.scroll.borrow_mut();
                scroll.offset = scroll.offset.saturating_sub(1);
                scroll.sticky_bottom = false;
                scroll.touch();
            }
            ChatMessage::ScrollDown => {
                let mut scroll = self.scroll.borrow_mut();
                scroll.offset = scroll.offset.saturating_add(1);
                scroll.touch();
            }
            ChatMessage::ScrollHalfPageUp => {
                let half = self.half_page();
                let mut scroll = self.scroll.borrow_mut();
                scroll.offset = scroll.offset.saturating_sub(half);
                scroll.sticky_bottom = false;
                scroll.touch();
            }
            ChatMessage::ScrollHalfPageDown => {
                let half = self.half_page();
                let mut scroll = self.scroll.borrow_mut();
                scroll.offset = scroll.offset.saturating_add(half);
                scroll.touch();
            }
            ChatMessage::ScrollPageUp => {
                let page = self.page();
                let mut scroll = self.scroll.borrow_mut();
                scroll.offset = scroll.offset.saturating_sub(page);
                scroll.sticky_bottom = false;
                scroll.touch();
            }
            ChatMessage::ScrollPageDown => {
                let page = self.page();
                let mut scroll = self.scroll.borrow_mut();
                scroll.offset = scroll.offset.saturating_add(page);
                scroll.touch();
            }
            ChatMessage::Mouse { kind, column, row } => {
                self.handle_mouse(kind, column, row);
            }
            ChatMessage::Wheel { up, column, row } => {
                if self.in_history(column, row) {
                    self.wheel(up);
                }
            }
            ChatMessage::ScrollbarTick => {
                let rect = self.history_rect.get();
                let total = self.total_height.get();
                let mut scroll = self.scroll.borrow_mut();
                let Some(hold) = scroll.bar_hold else {
                    return;
                };
                let now = Instant::now();
                if now < hold.next {
                    return;
                }
                let viewport = u32::from(rect.height);
                if bar_area(rect, total).is_some() && scroll.page(hold.dir, viewport, total) {
                    scroll.touch();
                    scroll.bar_hold = Some(BarHold {
                        dir: hold.dir,
                        next: now + BAR_REPEAT_INTERVAL,
                    });
                } else {
                    // Reached the end (or the bar is gone): stop repeating
                    // until a fresh press.
                    scroll.bar_hold = None;
                    scroll.touch();
                }
            }
            ChatMessage::ScrollbarCancel => {
                let mut scroll = self.scroll.borrow_mut();
                scroll.bar_grab = None;
                scroll.bar_hold = None;
            }
            ChatMessage::Pointer { column, row } => {
                self.pointer.set(Some((column, row)));
            }
            ChatMessage::ToggleLastTool => self.toggle_last_tool(),
            ChatMessage::SteeredQueued { content } => {
                let mut turn = TurnData::new(Role::User);
                turn.set_blocks(vec![Block::Steered(SteeredPrompt::new(content))], false);
                self.steered.borrow_mut().push(turn);
            }
            ChatMessage::SteeredDispatched => {
                let mut steered = self.steered.borrow_mut();
                if !steered.is_empty() {
                    steered.remove(0);
                    drop(steered);
                    self.remap_after_steered_removed();
                }
            }
            ChatMessage::SteeredRecalled => {
                self.steered.borrow_mut().pop();
                let removed = self.turns.borrow().len() + 1 + self.steered.borrow().len();
                self.clear_selection_from(removed);
            }
            ChatMessage::SteeredCleared => {
                self.steered.borrow_mut().clear();
                let from = self.turns.borrow().len() + 1;
                self.clear_selection_from(from);
            }
            ChatMessage::SpinnerUpdate => {
                let env = ChatEnv {
                    lsp_diagnostics: &self.lsp_diagnostics,
                    rev: self.env_rev,
                    media: &self.media,
                };
                if let Some(turn) = self.in_flight.get_mut() {
                    turn.refresh_spinners(&env);
                }
                if let Some(turn) = self.turns.get_mut().last_mut()
                    && turn.has_running_tool()
                {
                    turn.refresh_spinners(&env);
                }
            }
        }
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect, focused: Option<BlockAddr>) {
        self.history_rect.set(area);
        let content_width = area.width.saturating_sub(1);
        if content_width == 0 || area.height == 0 {
            return;
        }
        let viewport = u32::from(area.height);
        self.viewport.set(viewport);
        let mut turns = self.turns.borrow_mut();
        let mut in_flight = self.in_flight.borrow_mut();

        if self.width.get() != content_width {
            self.width.set(content_width);
            self.clear_selection();
            for slot in turns.iter_mut() {
                slot.cache = None;
            }
            if let Some(turn) = in_flight.as_mut() {
                turn.cache = None;
            }
        }

        let env = ChatEnv {
            lsp_diagnostics: &self.lsp_diagnostics,
            rev: self.env_rev,
            media: &self.media,
        };
        let env_rev = self.env_rev;
        let streaming = self.streaming;
        let interrupted = self.interrupted;
        let turns_len = turns.len();

        let mut heights: Vec<u32> = turns
            .iter()
            .map(|slot| slot.height(content_width, env_rev))
            .collect();
        heights.push(
            in_flight
                .as_ref()
                .map_or(0, |turn| turn.height(content_width, env_rev)),
        );
        {
            let steered = self.steered.borrow();
            for slot in steered.iter() {
                heights.push(slot.height(content_width, env_rev));
            }
        }

        let sticky = self.scroll.borrow().sticky_bottom;
        let pending = self.scroll.borrow_mut().pending_anchor.take();
        let anchor = (!sticky)
            .then(|| pending.unwrap_or_else(|| locate(&heights, self.scroll.borrow().offset)));

        let offset = self.scroll.borrow().offset;
        let overscan = viewport;
        let lo = offset.saturating_sub(overscan);
        let hi = offset + viewport + overscan;

        {
            let stored = self.stored.as_ref();
            let toggled = &self.toggled;
            let title_toggled = &self.title_toggled;
            let code_collapsed = &self.code_collapsed;
            let mut y = 0u32;
            for (i, slot) in turns.iter_mut().enumerate() {
                let h = heights[i];
                if y + h > lo && y < hi {
                    let marker = interrupted && !streaming && i + 1 == turns_len;
                    if slot.blocks.is_none() {
                        let session = stored.expect("lazy turn without stored session");
                        slot.materialize(
                            || materialize_blocks(session, i),
                            toggled,
                            title_toggled,
                            code_collapsed,
                            i,
                            marker,
                        );
                    }
                    slot.ensure_cache(
                        i,
                        content_width,
                        &env,
                        env_rev,
                        TurnFlags {
                            in_flight: false,
                            interrupted_marker: marker,
                        },
                    );
                    heights[i] = slot.height(content_width, env_rev);
                }
                y += h;
            }
            if let Some(turn) = in_flight.as_mut() {
                let h = heights[turns_len];
                if y + h > lo && y < hi {
                    turn.ensure_cache(
                        turns_len,
                        content_width,
                        &env,
                        env_rev,
                        TurnFlags {
                            in_flight: true,
                            interrupted_marker: false,
                        },
                    );
                    heights[turns_len] = turn.height(content_width, env_rev);
                }
            }
            y += heights[turns_len];
            let mut steered = self.steered.borrow_mut();
            for (i, slot) in steered.iter_mut().enumerate() {
                let idx = turns_len + 1 + i;
                let h = heights[idx];
                if y + h > lo && y < hi {
                    slot.ensure_cache(
                        idx,
                        content_width,
                        &env,
                        env_rev,
                        TurnFlags {
                            in_flight: false,
                            interrupted_marker: false,
                        },
                    );
                    heights[idx] = slot.height(content_width, env_rev);
                }
                y += h;
            }
        }

        let total: u32 = heights.iter().sum();
        self.total_height.set(total);
        {
            let mut scroll = self.scroll.borrow_mut();
            if scroll.sticky_bottom {
                scroll.offset = total.saturating_sub(viewport);
            } else if let Some((turn_idx, intra)) = anchor {
                let start: u32 = heights.iter().take(turn_idx).sum();
                let h = heights.get(turn_idx).copied().unwrap_or(0);
                scroll.offset = start
                    .saturating_add(intra.min(h.saturating_sub(1)))
                    .min(total.saturating_sub(viewport));
            } else {
                scroll.offset = scroll.offset.min(total.saturating_sub(viewport));
            }
            scroll.sticky_bottom = scroll.offset >= total.saturating_sub(viewport);
            scroll.anchor = if scroll.sticky_bottom { None } else { anchor };
        }
        let scroll_y = self.scroll.borrow().offset;

        {
            let buf = frame.buffer_mut();
            let stored = self.stored.as_ref();
            let toggled = &self.toggled;
            let title_toggled = &self.title_toggled;
            let code_collapsed = &self.code_collapsed;
            let mut y = 0u32;
            for (i, slot) in turns.iter_mut().enumerate() {
                let mut h = heights[i];
                if y + h > scroll_y && y < scroll_y + viewport {
                    if slot.blocks.is_none() {
                        let session = stored.expect("lazy turn without stored session");
                        slot.materialize(
                            || materialize_blocks(session, i),
                            toggled,
                            title_toggled,
                            code_collapsed,
                            i,
                            interrupted && !streaming && i + 1 == turns_len,
                        );
                    }
                    slot.ensure_cache(
                        i,
                        content_width,
                        &env,
                        env_rev,
                        TurnFlags {
                            in_flight: false,
                            interrupted_marker: interrupted && !streaming && i + 1 == turns_len,
                        },
                    );
                    h = slot.height(content_width, env_rev);
                    heights[i] = h;
                    if let Some(cache) = slot.cache() {
                        paint_turn(cache, y, scroll_y, area, content_width, buf);
                    }
                }
                y += h;
            }
            let in_flight_h = if let Some(turn) = in_flight.as_mut() {
                let h = turn.height(content_width, env_rev);
                if y + h > scroll_y && y < scroll_y + viewport {
                    turn.ensure_cache(
                        turns_len,
                        content_width,
                        &env,
                        env_rev,
                        TurnFlags {
                            in_flight: true,
                            interrupted_marker: false,
                        },
                    );
                    if let Some(cache) = turn.cache() {
                        paint_turn(cache, y, scroll_y, area, content_width, buf);
                    }
                }
                Some(h)
            } else {
                None
            };
            y += in_flight_h.unwrap_or(0);
            let mut steered = self.steered.borrow_mut();
            for (i, slot) in steered.iter_mut().enumerate() {
                let idx = turns_len + 1 + i;
                let mut h = slot.height(content_width, env_rev);
                if y + h > scroll_y && y < scroll_y + viewport {
                    slot.ensure_cache(
                        idx,
                        content_width,
                        &env,
                        env_rev,
                        TurnFlags {
                            in_flight: false,
                            interrupted_marker: false,
                        },
                    );
                    h = slot.height(content_width, env_rev);
                    if let Some(cache) = slot.cache() {
                        paint_turn(cache, y, scroll_y, area, content_width, buf);
                    }
                }
                y += h;
            }

            let needle = self.search.borrow().clone();
            if let Some(needle) = needle {
                let count = self.paint_search_overlay(
                    &turns,
                    &in_flight,
                    &steered,
                    &heights,
                    turns_len,
                    scroll_y,
                    area,
                    content_width,
                    buf,
                    &needle,
                );
                self.search_matches.set(count);
            } else {
                self.search_matches.set(0);
            }

            if self.selection.borrow().is_some() {
                self.paint_selection_overlay(
                    &turns,
                    &in_flight,
                    &steered,
                    &heights,
                    turns_len,
                    scroll_y,
                    area,
                    content_width,
                    buf,
                );
            }

            if let Some(addr) = focused
                && area.x > 0
                && let Some(span) =
                    self.focused_block_span(&turns, &in_flight, &steered, &heights, turns_len, addr)
            {
                let top = span.0.max(scroll_y);
                let bottom = span.1.min(scroll_y + viewport);
                if top < bottom {
                    let x = area.x - 1;
                    let visible_top = area.y + u16::try_from(top - scroll_y).unwrap_or(u16::MAX);
                    let visible_bottom =
                        area.y + u16::try_from(bottom - scroll_y).unwrap_or(u16::MAX);
                    for y in visible_top..visible_bottom.min(area.bottom()) {
                        if let Some(cell) = buf.cell_mut((x, y)) {
                            cell.set_symbol(FOCUS_BAR);
                            cell.set_style(Style::new().fg(theme::accent()));
                        }
                    }
                }
            }
        }

        self.render_scrollbar(frame, area, scroll_y, total);
        self.evict(&mut turns, scroll_y, viewport);
    }

    /// Draw the open subagent drawer into `area`: a right-hand window over the
    /// chat — an opaque surface with a seam on its left edge, a title row, then
    /// the spawn's instruction and its own chat (reasoning, text, tool calls),
    /// following the bottom while the subagent streams unless the reader
    /// scrolled away.
    pub fn view_drawer(&self, frame: &mut Frame<'_>, area: Rect) {
        if area.width < 12 || area.height < 5 {
            return;
        }
        let Some(state) = *self.drawer.borrow() else {
            return;
        };
        let turns_len = self.turns.borrow().len();
        if state.target.turn < turns_len {
            let needs = self
                .turns
                .borrow()
                .get(state.target.turn)
                .is_some_and(|turn| turn.blocks.is_none());
            if needs {
                let mut turns = self.turns.borrow_mut();
                let toggled = &self.toggled;
                let title_toggled = &self.title_toggled;
                let code_collapsed = &self.code_collapsed;
                let stored = self.stored.as_ref();
                let interrupted = self.interrupted;
                let streaming = self.streaming;
                if let (Some(slot), Some(session)) = (turns.get_mut(state.target.turn), stored) {
                    slot.materialize(
                        || materialize_blocks(session, state.target.turn),
                        toggled,
                        title_toggled,
                        code_collapsed,
                        state.target.turn,
                        interrupted && !streaming && state.target.turn + 1 == turns_len,
                    );
                }
            }
        }
        let env = ChatEnv {
            lsp_diagnostics: &self.lsp_diagnostics,
            rev: self.env_rev,
            media: &self.media,
        };
        // The seam takes one column on the left, the content is inset one more
        // column and keeps a strip of padding on the right.
        let content = Rect {
            x: area.x + 2,
            y: area.y + 2,
            width: area.width.saturating_sub(4),
            height: area.height.saturating_sub(3),
        };
        let (title, segments) = {
            let turns = self.turns.borrow();
            let in_flight = self.in_flight.borrow();
            let block = if state.target.turn < turns_len {
                turns
                    .get(state.target.turn)
                    .and_then(|turn| turn.blocks.as_ref())
                    .and_then(|blocks| blocks.get(state.target.block))
            } else {
                in_flight
                    .as_ref()
                    .and_then(|turn| turn.blocks.as_deref())
                    .and_then(|blocks| blocks.get(state.target.block))
            };
            let Some(Block::Subagent(subagent)) = block else {
                return;
            };
            (
                drawer_title(subagent),
                subagent.view_drawer(content.width, &env),
            )
        };
        let buf = frame.buffer_mut();
        // The drawer is an opaque surface: clear the cells the chat behind it
        // painted, then lay the seam, title and divider over it.
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.reset();
                    cell.set_symbol(" ");
                    cell.set_style(Style::new().bg(theme::overlay()));
                }
            }
        }
        for y in area.top()..area.bottom() {
            if let Some(cell) = buf.cell_mut((area.x, y)) {
                cell.set_symbol("│");
                cell.set_style(Style::new().fg(theme::popup_border()).bg(theme::overlay()));
            }
        }
        let title_area = Rect {
            x: content.x,
            y: area.y,
            width: content.width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::raw(title)).fg(theme::accent()).bold())
                .style(Style::new().bg(theme::overlay())),
            title_area,
        );
        let divider =
            Line::from(Span::raw("─".repeat(usize::from(content.width))).fg(theme::text_muted()));
        frame.render_widget(
            Paragraph::new(divider).style(Style::new().bg(theme::overlay())),
            Rect {
                x: content.x,
                y: area.y + 1,
                width: content.width,
                height: 1,
            },
        );
        let heights: Vec<u32> = segments
            .iter()
            .map(|seg| seg.measure(content.width))
            .collect();
        let total: u32 = heights.iter().sum();
        let viewport = u32::from(content.height);
        self.drawer_viewport.set(viewport);
        self.drawer_total.set(total);
        let offset = {
            let mut drawer = self.drawer.borrow_mut();
            let Some(state) = drawer.as_mut() else {
                return;
            };
            let max_scroll = total.saturating_sub(viewport);
            if state.sticky_bottom {
                state.offset = max_scroll;
            }
            state.offset = state.offset.min(max_scroll);
            state.offset
        };
        let buf = frame.buffer_mut();
        let mut y = 0u32;
        for (seg, h) in segments.iter().zip(heights.iter()) {
            let h = *h;
            if y + h > offset && y < offset + viewport {
                seg.paint(content, offset, y, h, content.width, buf);
            }
            y += h;
        }
    }

    /// Tint the selected content rows after the paint pass. Geometry-only:
    /// interior rows tint the full content width, boundary rows from the
    /// selection's column, snapped outward around wide glyphs.
    #[allow(clippy::too_many_arguments)]
    fn paint_selection_overlay(
        &self,
        turns: &[TurnData],
        in_flight: &Option<TurnData>,
        steered: &[TurnData],
        heights: &[u32],
        turns_len: usize,
        scroll_y: u32,
        clip: Rect,
        content_width: u16,
        buf: &mut Buffer,
    ) {
        let sel = *self.selection.borrow();
        let Some((start, end)) = sel.as_ref().and_then(SelRange::ordered) else {
            return;
        };
        let viewport = u32::from(clip.height);
        let mut y = 0u32;
        for (i, h) in heights.iter().enumerate() {
            let cache = if i < turns_len {
                turns.get(i).and_then(|slot| slot.cache.as_ref())
            } else if i == turns_len {
                in_flight.as_ref().and_then(|slot| slot.cache.as_ref())
            } else {
                steered
                    .get(i - turns_len - 1)
                    .and_then(|slot| slot.cache.as_ref())
            };
            let turn_idx = i;
            let h = *h;
            if turn_idx < start.turn || turn_idx > end.turn {
                y += h;
                continue;
            }
            let lo = if turn_idx == start.turn {
                start.row.min(h.saturating_sub(1))
            } else {
                0
            };
            let hi = if turn_idx == end.turn {
                end.row.saturating_add(1).min(h)
            } else {
                h
            };
            if lo >= hi {
                y += h;
                continue;
            }
            if let Some(cache) = cache {
                for seg in &cache.segs {
                    let seg_lo = seg.start.max(lo).max(scroll_y.saturating_sub(y));
                    let seg_hi = (seg.start + seg.height)
                        .min(hi)
                        .min((scroll_y + viewport).saturating_sub(y));
                    if seg_lo >= seg_hi {
                        continue;
                    }
                    for row in seg_lo..seg_hi {
                        let global = y + row;
                        let (x0, x1) = sel_columns(turn_idx, row, &start, &end, content_width);
                        if x0 >= x1 {
                            continue;
                        }
                        let screen_y =
                            clip.y + u16::try_from(global - scroll_y).unwrap_or(u16::MAX);
                        tint_row(
                            buf,
                            clip,
                            content_width,
                            screen_y,
                            x0,
                            x1,
                            theme::selection(),
                        );
                    }
                }
            }
            y += h;
        }
    }

    /// Tint the search matches after the paint pass: each visible wrapped
    /// row's painted text is matched against the needle and every occurrence
    /// gets the search-match background. Returns the number of tints painted
    /// — the tooltip's on-screen match count. Geometry-only, so no render
    /// cache is touched; the needle is matched against each row's painted
    /// text independently, so a needle split across a wrap boundary or two
    /// adjacent segments is not highlighted (documented v1 limit).
    #[allow(clippy::too_many_arguments)]
    fn paint_search_overlay(
        &self,
        turns: &[TurnData],
        in_flight: &Option<TurnData>,
        steered: &[TurnData],
        heights: &[u32],
        turns_len: usize,
        scroll_y: u32,
        clip: Rect,
        content_width: u16,
        buf: &mut Buffer,
        needle: &str,
    ) -> usize {
        let viewport = u32::from(clip.height);
        let mut count = 0usize;
        let mut y = 0u32;
        for (i, h) in heights.iter().enumerate() {
            let cache = if i < turns_len {
                turns.get(i).and_then(|slot| slot.cache.as_ref())
            } else if i == turns_len {
                in_flight.as_ref().and_then(|slot| slot.cache.as_ref())
            } else {
                steered
                    .get(i - turns_len - 1)
                    .and_then(|slot| slot.cache.as_ref())
            };
            if let Some(cache) = cache {
                let h = *h;
                let lo = scroll_y.saturating_sub(y);
                let hi = (scroll_y + viewport).saturating_sub(y).min(h);
                for seg in &cache.segs {
                    let seg_lo = seg.start.max(lo);
                    let seg_hi = (seg.start + seg.height).min(hi);
                    if seg_lo >= seg_hi {
                        continue;
                    }
                    for row in seg_lo..seg_hi {
                        let screen_y =
                            clip.y + u16::try_from(y + row - scroll_y).unwrap_or(u16::MAX);
                        count += tint_search_row(
                            &seg.segment,
                            row - seg.start,
                            content_width,
                            clip,
                            screen_y,
                            buf,
                            needle,
                        );
                    }
                }
            }
            y += h;
        }
        count
    }

    /// Borrow a turn slot by selection-space index: committed turns, then
    /// the in-flight turn, then the steered queue.
    fn with_turn<R>(&self, turn_idx: usize, f: impl FnOnce(&TurnData) -> R) -> Option<R> {
        let turns_len = self.turns.borrow().len();
        if turn_idx < turns_len {
            let turns = self.turns.borrow();
            return turns.get(turn_idx).map(f);
        }
        if turn_idx == turns_len {
            let in_flight = self.in_flight.borrow();
            return in_flight.as_ref().map(f);
        }
        let steered = self.steered.borrow();
        steered.get(turn_idx.checked_sub(turns_len + 1)?).map(f)
    }

    fn turn_count(&self) -> usize {
        self.turns.borrow().len()
            + usize::from(self.in_flight.borrow().is_some())
            + self.steered.borrow().len()
    }

    fn turn_height(&self, turn_idx: usize, width: u16) -> u32 {
        self.with_turn(turn_idx, |turn| turn.height(width, self.env_rev))
            .unwrap_or(0)
    }

    /// The content-space position under a terminal cell, `None` outside the
    /// history pane or past the last turn.
    fn sel_pos_at(&self, column: u16, row: u16) -> Option<SelPos> {
        if !self.in_history(column, row) {
            return None;
        }
        let rect = self.history_rect.get();
        let content_y = self.scroll.borrow().offset + u32::from(row - rect.y);
        let width = self.width.get();
        if width == 0 {
            return None;
        }
        let mut start = 0u32;
        for i in 0..self.turn_count() {
            let h = self.turn_height(i, width);
            if content_y < start + h {
                return Some(SelPos {
                    turn: i,
                    row: content_y - start,
                    col: column - rect.x,
                });
            }
            start += h;
        }
        None
    }

    fn handle_mouse(&mut self, kind: MouseKind, column: u16, row: u16) {
        if self.bar_mouse(kind, column, row) {
            return;
        }
        match kind {
            MouseKind::Down => {
                let mut scroll = self.scroll.borrow_mut();
                scroll.bar_grab = None;
                scroll.bar_hold = None;
                drop(scroll);
                self.clear_selection();
                self.dragging.set(false);
                let Some(pos) = self.sel_pos_at(column, row) else {
                    return;
                };
                if self.escalated_click(pos) {
                    return;
                }
                *self.selection.borrow_mut() = Some(SelRange {
                    anchor: pos,
                    head: pos,
                });
                self.dragging.set(true);
            }
            MouseKind::Drag => {
                if !self.dragging.get() {
                    return;
                }
                if let Some(pos) = self.sel_pos_at(column, row)
                    && let Some(sel) = self.selection.borrow_mut().as_mut()
                {
                    sel.head = pos;
                }
                self.drag_auto_scroll(row);
            }
            MouseKind::Up => {
                if !self.dragging.get() {
                    return;
                }
                self.dragging.set(false);
                let range = *self.selection.borrow();
                let Some(range) = range else { return };
                if range.drag_distance() < CLICK_SLOP {
                    self.clear_selection();
                    self.handle_click(column, row);
                } else if range.ordered().is_some() {
                    self.pending_copy.set(true);
                }
            }
        }
    }

    /// Scrollbar interaction, which owns the gutter column the history text
    /// never paints in. A press on the thumb grabs it and the drag that follows
    /// keeps it under the pointer (off the column too — a grab owns the pointer
    /// until release); a press on the track pages toward the click and keeps
    /// repeating while the button stays held; a press on a faded bar only wakes
    /// it, so an invisible gutter never scrolls the view by surprise. `true`
    /// when the event was the bar's, which keeps the selection pass out of the
    /// gutter.
    fn bar_mouse(&mut self, kind: MouseKind, column: u16, row: u16) -> bool {
        let rect = self.history_rect.get();
        let bar = bar_area(rect, self.total_height.get());
        match kind {
            MouseKind::Down => {
                if !Self::in_gutter(rect, column, row) {
                    return false;
                }
                let Some(bar) = bar else {
                    // The content fits: the gutter is bare chrome, not text.
                    let mut scroll = self.scroll.borrow_mut();
                    scroll.bar_grab = None;
                    scroll.bar_hold = None;
                    return true;
                };
                let total = self.total_height.get();
                let viewport = u32::from(rect.height);
                let track = u32::from(bar.height);
                let pointer = u32::from(row - bar.y);
                let mut scroll = self.scroll.borrow_mut();
                // The bar is awake when it is on screen: revealed by the
                // hover the pointer is still doing, or by recent scroll
                // activity. A press on a hidden bar only wakes it.
                let awake = scroll.bar_awake() || self.bar_hovered();
                scroll.touch();
                scroll.bar_grab = None;
                scroll.bar_hold = None;
                if !awake {
                    // The bar was faded: the press only brings it back.
                    return true;
                }
                let (start, len) = thumb_span(track, viewport, total, scroll.offset);
                if pointer >= start && pointer < start + len {
                    scroll.bar_grab = Some(pointer - start);
                } else {
                    // Off the thumb: page toward the click, and repeat while
                    // the button stays held.
                    let dir = if pointer < start {
                        BarPage::Up
                    } else {
                        BarPage::Down
                    };
                    if scroll.page(dir, viewport, total) {
                        scroll.bar_hold = Some(BarHold {
                            dir,
                            next: Instant::now() + BAR_REPEAT_DELAY,
                        });
                    }
                }
                true
            }
            MouseKind::Drag => {
                let mut scroll = self.scroll.borrow_mut();
                let Some(grab) = scroll.bar_grab else {
                    // A held track press keeps the pointer; otherwise the drag
                    // may belong to a text selection.
                    return scroll.bar_hold.is_some();
                };
                let Some(bar) = bar else {
                    scroll.bar_grab = None;
                    return true;
                };
                let total = self.total_height.get();
                let viewport = u32::from(rect.height);
                let track = u32::from(bar.height);
                let pointer = u32::from(row.saturating_sub(bar.y)).min(track - 1);
                scroll.offset =
                    offset_for_thumb_start(pointer.saturating_sub(grab), track, viewport, total);
                // Releasing bottom-follow is what makes the drag stick; landing
                // on the last row re-engages it, exactly as the next frame's
                // clamp would.
                scroll.sticky_bottom = scroll.offset >= total.saturating_sub(viewport);
                scroll.touch();
                true
            }
            MouseKind::Up => {
                let mut scroll = self.scroll.borrow_mut();
                let grab = scroll.bar_grab.take().is_some();
                let hold = scroll.bar_hold.take().is_some();
                grab || hold
            }
        }
    }

    /// Whether a cell is inside the history pane's reserved gutter column —
    /// the scrollbar's column, which no history text reaches.
    fn in_gutter(rect: Rect, column: u16, row: u16) -> bool {
        rect.width > 0
            && rect.height > 0
            && column + 1 == rect.right()
            && row >= rect.y
            && row < rect.y + rect.height
    }

    /// One row of auto-scroll when a drag reaches a viewport edge; the
    /// sticky-bottom state re-engages at the bottom through the next view.
    fn drag_auto_scroll(&self, row: u16) {
        let rect = self.history_rect.get();
        if rect.height == 0 {
            return;
        }
        let mut scroll = self.scroll.borrow_mut();
        if row <= rect.y {
            scroll.offset = scroll.offset.saturating_sub(1);
            scroll.sticky_bottom = false;
        } else if row + 1 >= rect.y + rect.height {
            scroll.offset = scroll.offset.saturating_add(1);
        }
    }

    fn clear_selection(&self) {
        *self.selection.borrow_mut() = None;
        self.pending_copy.set(false);
    }

    /// Escalate a same-cell click inside [`MULTI_CLICK_WINDOW`]: double
    /// selects the word, triple the whole logical row. The selection is
    /// final (dragging stays disarmed, copy is flagged); `true` when the
    /// click was consumed, so a failed resolve falls through to point start.
    fn escalated_click(&self, pos: SelPos) -> bool {
        let now = Instant::now();
        let count = match *self.last_click.borrow() {
            Some((last, at, count))
                if last == pos && now.duration_since(at) <= MULTI_CLICK_WINDOW =>
            {
                (count % 3) + 1
            }
            _ => 1,
        };
        *self.last_click.borrow_mut() = Some((pos, now, count));
        if count == 1 {
            return false;
        }
        let width = self.width.get();
        if width == 0 {
            return false;
        }
        let span = if count >= 3 {
            self.logical_row_range(pos, width)
        } else {
            self.word_range(pos)
        };
        let Some((anchor, head)) = span else {
            return false;
        };
        *self.selection.borrow_mut() = Some(SelRange { anchor, head });
        self.pending_copy.set(true);
        true
    }

    /// Resolve the visual row under `pos` for word/row picking.
    fn resolved_visual_row(&self, pos: SelPos) -> Option<ResolvedRow> {
        let width = self.width.get();
        self.with_turn(pos.turn, |slot| {
            let cache = slot.cache.as_ref()?;
            for seg in &cache.segs {
                if pos.row >= seg.start && pos.row < seg.start + seg.height {
                    return seg.segment.locate_row(pos.row - seg.start, width);
                }
            }
            None
        })
        .flatten()
    }

    /// The whitespace-delimited run of the visual row under `pos`.
    fn word_range(&self, pos: SelPos) -> Option<(SelPos, SelPos)> {
        let resolved = self.resolved_visual_row(pos)?;
        let text = visual_row_text(
            &resolved.line(),
            resolved.text_width,
            resolved.trim,
            resolved.wrap_index,
        );
        let text_col = usize::from(pos.col.saturating_sub(resolved.pad_x));
        let mut hit: Option<(usize, usize)> = None;
        let mut run_start: Option<usize> = None;
        let mut x = 0usize;
        for c in text.chars() {
            let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if c.is_whitespace() {
                if let Some(s) = run_start.take()
                    && text_col >= s
                    && text_col < x
                {
                    hit = Some((s, x));
                    break;
                }
            } else {
                run_start.get_or_insert(x);
            }
            x += w;
        }
        if hit.is_none()
            && let Some(s) = run_start
        {
            hit = Some((s, x));
        }
        let (start, end) = hit?;
        if start >= end {
            return None;
        }
        let anchor = SelPos {
            turn: pos.turn,
            row: pos.row,
            col: resolved.pad_x.saturating_add(start as u16),
        };
        let head = SelPos {
            turn: pos.turn,
            row: pos.row,
            col: resolved.pad_x.saturating_add(end as u16),
        };
        Some((anchor, head))
    }

    /// The full logical row (all wraps) under `pos`, spanning the row's
    /// content range so copy emits the clean logical text.
    fn logical_row_range(&self, pos: SelPos, width: u16) -> Option<(SelPos, SelPos)> {
        let resolved = self.resolved_visual_row(pos)?;
        let first = pos.row.saturating_sub(resolved.wrap_index);
        let last = pos.row.saturating_add(
            resolved
                .wrap_total
                .saturating_sub(1)
                .saturating_sub(resolved.wrap_index),
        );
        let anchor = SelPos {
            turn: pos.turn,
            row: first,
            col: 0,
        };
        let head = SelPos {
            turn: pos.turn,
            row: last,
            col: width,
        };
        Some((anchor, head))
    }

    /// Re-address the selection after the in-flight turn committed: its
    /// index now addresses the committed turn; steered turns shift by one.
    fn remap_after_commit(&self) {
        let in_flight_idx = self.turns.borrow().len().saturating_sub(1);
        if let Some(sel) = self.selection.borrow_mut().as_mut() {
            for pos in [&mut sel.anchor, &mut sel.head] {
                if pos.turn > in_flight_idx {
                    pos.turn += 1;
                }
            }
        }
    }

    /// Re-address the selection after steered[0] was dispatched: turns at
    /// its old index are gone, later steered turns shift down by one.
    fn remap_after_steered_removed(&self) {
        let removed = self.turns.borrow().len() + 1;
        if let Some(sel) = self.selection.borrow_mut().as_mut() {
            for pos in [&mut sel.anchor, &mut sel.head] {
                if pos.turn > removed {
                    pos.turn -= 1;
                }
            }
        }
        self.clear_selection_from(removed);
    }

    /// Drop the selection when it references a turn at or past `from`
    /// (removed steered turn, wiped in-flight, session replacement).
    fn clear_selection_from(&self, from: usize) {
        if self
            .selection
            .borrow()
            .as_ref()
            .is_some_and(|sel| sel.anchor.turn >= from || sel.head.turn >= from)
        {
            self.clear_selection();
        }
    }

    /// Materialize + render a turn on demand from `update` paths (toggle,
    /// click) outside the render loop.
    fn ensure_materialized(&mut self, turn_idx: usize) {
        let marker = {
            let turns = self.turns.borrow();
            match turns.get(turn_idx) {
                Some(slot) if slot.blocks.is_some() => return,
                _ => self.interrupted && !self.streaming && turn_idx + 1 == turns.len(),
            }
        };
        let mut turns = self.turns.borrow_mut();
        let Some(slot) = turns.get_mut(turn_idx) else {
            return;
        };
        if slot.blocks.is_some() {
            return;
        }
        let Some(session) = self.stored.as_ref() else {
            return;
        };
        slot.materialize(
            || materialize_blocks(session, turn_idx),
            &self.toggled,
            &self.title_toggled,
            &self.code_collapsed,
            turn_idx,
            marker,
        );
    }

    /// Find the block a finish, a promotion, or a streamed shell chunk belongs
    /// to and apply it. Both carry the provider's call id when the core could
    /// resolve it, so batched calls of one tool (all in flight at once — and
    /// their streamed shell output) each land on their own block; the
    /// name match is only a fallback for events without an id.
    ///
    /// A call queued for a concurrency slot is in flight like a running one and
    /// takes its own events (the promotion that starts it, and — on a cut turn —
    /// its kill); [`find_tool_block`] keeps a chunk of an ambiguous call off it.
    fn with_running_tool(
        &mut self,
        name: &str,
        call_id: Option<&str>,
        apply: impl FnOnce(&mut Block) -> bool,
    ) -> bool {
        let is_match = |block: &Block| {
            if !block.tool_is_active() {
                return false;
            }
            let own = block.tool_call_id().unwrap_or_default();
            match call_id.filter(|id| !id.is_empty()) {
                Some(id) if !own.is_empty() => id == own,
                _ => block.tool_matches(name, None),
            }
        };
        let mut in_flight = self.in_flight.borrow_mut();
        if let Some(turn) = in_flight.as_mut()
            && let Some(blocks) = turn.blocks.as_mut()
            && let Some(block) = find_tool_block(blocks, is_match)
        {
            return apply(block);
        }
        // A finish that arrives after the turn was committed (a straggler
        // drained late) still lands on its block in the committed turn; the
        // rev bump forces the cached render to rebuild.
        let mut turns = self.turns.borrow_mut();
        for turn in turns.iter_mut().rev() {
            let Some(blocks) = turn.blocks.as_mut() else {
                continue;
            };
            let Some(block) = find_tool_block(blocks, is_match) else {
                continue;
            };
            let updated = apply(block);
            if updated {
                turn.rev += 1;
                turn.refresh_est(false);
            }
            return updated;
        }
        false
    }

    /// Find the subagent block spawned by the main-agent call `call_id` (in
    /// the in-flight turn, else a straggler in a committed turn) and apply an
    /// inner-chat update to it.
    fn with_subagent(
        &mut self,
        call_id: &str,
        apply: impl FnOnce(&mut SubagentBlock) -> bool,
    ) -> bool {
        if call_id.is_empty() {
            return false;
        }
        let is_match = |block: &Block| block.subagent_call_id() == Some(call_id);
        let mut in_flight = self.in_flight.borrow_mut();
        if let Some(turn) = in_flight.as_mut()
            && let Some(blocks) = turn.blocks.as_mut()
            && let Some(block) = blocks.iter_mut().rev().find(|block| is_match(block))
            && let Some(subagent) = block.as_subagent_mut()
        {
            let changed = apply(subagent);
            if changed {
                turn.rev += 1;
                turn.refresh_est(false);
            }
            return changed;
        }
        let mut turns = self.turns.borrow_mut();
        for turn in turns.iter_mut().rev() {
            let Some(blocks) = turn.blocks.as_mut() else {
                continue;
            };
            let Some(block) = blocks.iter_mut().rev().find(|block| is_match(block)) else {
                continue;
            };
            let Some(subagent) = block.as_subagent_mut() else {
                continue;
            };
            let changed = apply(subagent);
            if changed {
                turn.rev += 1;
                turn.refresh_est(false);
            }
            return changed;
        }
        false
    }

    /// Whether the subagent drawer is open.
    pub fn is_drawer_open(&self) -> bool {
        self.drawer.borrow().is_some()
    }

    /// Open the drawer on the subagent block at `addr` (materializing its
    /// turn first). A second call for the same block closes it again.
    pub fn open_drawer(&mut self, addr: BlockAddr) {
        let same = self
            .drawer
            .borrow()
            .is_some_and(|state| state.target == addr);
        if same {
            self.close_drawer();
            return;
        }
        self.clear_selection();
        let turns_len = self.turns.borrow().len();
        if addr.turn < turns_len {
            self.ensure_materialized(addr.turn);
            let is_subagent = self.turns.borrow()[addr.turn]
                .blocks
                .as_ref()
                .and_then(|blocks| blocks.get(addr.block))
                .is_some_and(Block::is_subagent);
            if !is_subagent {
                return;
            }
        } else {
            let is_subagent = self.in_flight.borrow().as_ref().is_some_and(|turn| {
                turn.blocks
                    .as_deref()
                    .and_then(|blocks| blocks.get(addr.block))
                    .is_some_and(Block::is_subagent)
            });
            if !is_subagent {
                return;
            }
        }
        *self.drawer.borrow_mut() = Some(DrawerState {
            target: addr,
            offset: 0,
            sticky_bottom: true,
        });
    }

    /// Close the drawer (Esc, Ctrl+O again, or the block it showed went away).
    pub fn close_drawer(&mut self) {
        *self.drawer.borrow_mut() = None;
    }

    /// Apply a drawer move: scroll the inner chat's viewport or close it.
    fn drawer_move(&mut self, mv: DrawerMove) {
        if matches!(mv, DrawerMove::Swallow) {
            return;
        }
        let mut drawer = self.drawer.borrow_mut();
        let Some(state) = drawer.as_mut() else {
            return;
        };
        if mv == DrawerMove::Close {
            *drawer = None;
            return;
        }
        let viewport = self.drawer_viewport.get();
        let total = self.drawer_total.get();
        let max_scroll = total.saturating_sub(viewport);
        let page = viewport.saturating_sub(1).max(1);
        let half = (viewport / 2).max(1);
        match mv {
            DrawerMove::Up => {
                state.offset = state.offset.saturating_sub(1);
                state.sticky_bottom = false;
            }
            DrawerMove::Down => {
                state.offset = state.offset.saturating_add(1).min(max_scroll);
                state.sticky_bottom = state.offset >= max_scroll;
            }
            DrawerMove::WheelUp => {
                state.offset = state.offset.saturating_sub(WHEEL_ROWS);
                state.sticky_bottom = false;
            }
            DrawerMove::WheelDown => {
                state.offset = state.offset.saturating_add(WHEEL_ROWS).min(max_scroll);
                state.sticky_bottom = state.offset >= max_scroll;
            }
            DrawerMove::HalfUp => {
                state.offset = state.offset.saturating_sub(half);
                state.sticky_bottom = false;
            }
            DrawerMove::HalfDown => {
                state.offset = state.offset.saturating_add(half).min(max_scroll);
                state.sticky_bottom = state.offset >= max_scroll;
            }
            DrawerMove::PageUp => {
                state.offset = state.offset.saturating_sub(page);
                state.sticky_bottom = false;
            }
            DrawerMove::PageDown => {
                state.offset = state.offset.saturating_add(page).min(max_scroll);
                state.sticky_bottom = state.offset >= max_scroll;
            }
            DrawerMove::Top => {
                state.offset = 0;
                state.sticky_bottom = false;
            }
            DrawerMove::Bottom => {
                state.offset = max_scroll;
                state.sticky_bottom = true;
            }
            DrawerMove::Close | DrawerMove::Swallow => {}
        }
    }

    fn touch_in_flight(&mut self) {
        if let Some(turn) = self.in_flight.borrow_mut().as_mut() {
            turn.rev += 1;
            turn.refresh_est(false);
        }
    }

    fn commit_done(&mut self) {
        if let Some(mut turn) = self.in_flight.borrow_mut().take() {
            turn.finish_thinking();
            turn.rev += 1;
            turn.refresh_est(false);
            self.turns.borrow_mut().push(turn);
            self.interrupted = false;
            self.remap_after_commit();
        }
        self.streaming = false;
    }

    fn commit_interrupted(&mut self) {
        if let Some(mut turn) = self.in_flight.borrow_mut().take() {
            turn.finish_thinking();
            turn.kill_running_tools();
            let has_content = turn.blocks.as_ref().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block.is_text()
                        || matches!(
                            block,
                            Block::Reasoning(_) | Block::Tool(_) | Block::Subagent(_)
                        )
                })
            });
            if has_content {
                self.interrupted = true;
                turn.rev += 1;
                turn.refresh_est(true);
                self.turns.borrow_mut().push(turn);
                self.remap_after_commit();
            } else {
                self.clear_selection_from(self.turns.borrow().len());
            }
        }
        self.streaming = false;
    }

    fn apply_session(&mut self, session: shuvarie_core::Session, scroll: ScrollInit) {
        self.clear_selection();
        self.close_drawer();
        let interrupted = session.last_assistant_interrupted();
        let ests = build_turn_ests(&session, interrupted);
        let len = ests.len();
        *self.turns.borrow_mut() = session
            .messages
            .iter()
            .enumerate()
            .zip(ests)
            .map(|((idx, message), est)| {
                let meta = session.message_meta.get(&(idx as u64)).cloned();
                TurnData::lazy(message.role, est, meta)
            })
            .collect();
        *self.in_flight.borrow_mut() = None;
        let saved_scroll = session.scroll;
        self.stored = Some(session);
        self.stored_len = len;
        self.streaming = false;
        self.interrupted = interrupted;
        self.toggled.clear();
        self.title_toggled.clear();
        self.code_collapsed.clear();
        let mut scroll_state = self.scroll.borrow_mut();
        scroll_state.bar_grab = None;
        scroll_state.bar_hold = None;
        match scroll {
            ScrollInit::Restore => {
                scroll_state.pending_anchor = None;
                scroll_state.anchor = None;
                scroll_state.sticky_bottom = saved_scroll.sticky;
                if !saved_scroll.sticky {
                    scroll_state.pending_anchor = saved_scroll
                        .anchor
                        .map(|(turn, row)| (turn as usize, row as u32));
                }
            }
            ScrollInit::Keep => {
                if !scroll_state.sticky_bottom {
                    scroll_state.pending_anchor = scroll_state.anchor;
                }
            }
        }
        drop(scroll_state);
        self.request_session_media();
    }

    /// Queue media requests for the stored session's image attachments (a
    /// load-shaped event just replaced it). Documents render chips without
    /// media, so only their images are requested.
    fn request_session_media(&mut self) {
        let borrowed = self.stored.clone();
        let Some(session) = &borrowed else {
            return;
        };
        let shas = session
            .messages
            .iter()
            .flat_map(|message| &message.attachments)
            .filter(|a| a.kind == AttachmentKind::Image)
            .map(|a| a.sha256.as_str());
        self.request_media(shas);
    }

    /// Queue media shas the store cannot serve yet; the session screen turns
    /// the queue into a `LoadMedia` effect.
    fn request_media<'a, I>(&mut self, shas: I)
    where
        I: IntoIterator<Item = &'a str>,
    {
        let missing = self.media.missing(shas);
        if !missing.is_empty() {
            *self.pending_media.borrow_mut() = missing.into_iter().collect();
        }
    }

    /// The pending media shas, draining them.
    pub fn take_media_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.pending_media.borrow_mut())
            .into_iter()
            .collect()
    }

    /// A media click waiting to open the viewer: the turn index and the
    /// clicked image's slot in that turn's attachment strip.
    pub fn take_media_open(&self) -> Option<(usize, u16)> {
        self.pending_media_open.replace(None)
    }

    /// The session's images in display order (committed turns from the
    /// stored session — its messages address turns 1:1 — then the live
    /// pushed turns), as (sha256, name) for the media viewer's gallery.
    pub fn image_inventory(&self) -> Vec<(String, String)> {
        self.image_scan()
            .into_iter()
            .map(|(item, _, _)| item)
            .collect()
    }

    /// A clicked (turn, image slot) resolved into the gallery:
    /// `(position, (sha, name))`.
    pub fn image_hit_item(&self, turn: usize, slot: u16) -> Option<(usize, (String, String))> {
        self.image_scan()
            .into_iter()
            .enumerate()
            .find(|(_, (_, hit_turn, hit_slot))| *hit_turn == turn && *hit_slot == slot)
            .map(|(pos, (item, _, _))| (pos, item))
    }

    fn image_scan(&self) -> Vec<((String, String), usize, u16)> {
        let mut out = Vec::new();
        // Committed turns read the stored session (lazy turns hold no
        // blocks); its messages address turns 1:1.
        if let Some(session) = self.stored.as_ref() {
            for (turn_idx, message) in session.messages.iter().enumerate() {
                out.extend(
                    message
                        .attachments
                        .iter()
                        .filter(|a| a.kind == AttachmentKind::Image)
                        .enumerate()
                        .map(|(slot, a)| {
                            ((a.sha256.clone(), a.name.clone()), turn_idx, slot as u16)
                        }),
                );
            }
        }
        // Live pushed turns (begun while streaming) are materialized at
        // build time: read their media blocks.
        let turns = self.turns.borrow();
        for turn_idx in self.stored_len..turns.len() {
            let Some(blocks) = turns[turn_idx].blocks.as_deref() else {
                continue;
            };
            for block in blocks {
                let Block::Media(media) = block else {
                    continue;
                };
                for (slot, (sha, name)) in media.image_slots().enumerate() {
                    out.push(((sha.to_string(), name.to_string()), turn_idx, slot as u16));
                }
            }
        }
        out
    }

    /// The image shas a materialized turn's media blocks hold (the
    /// between-frames render pass's work set).
    fn collect_media_shas(blocks: &[Block], out: &mut Vec<String>) {
        for block in blocks {
            if let Block::Media(media) = block {
                out.extend(media.image_shas().map(str::to_string));
            }
        }
    }

    /// Bump the revision of every turn holding a media block that gained one
    /// of the arrived shas: their caches re-render with the real images, and
    /// the first fresh render re-measures their heights.
    fn refresh_turns_with_media(&mut self, arrived: &[String]) {
        if arrived.is_empty() {
            return;
        }
        let gained = |turn: &TurnData| {
            turn.blocks.as_deref().is_some_and(|blocks| {
                blocks
                    .iter()
                    .filter_map(|block| match block {
                        Block::Media(boxed) => Some(boxed.image_shas()),
                        _ => None,
                    })
                    .any(|mut iter| iter.any(|sha| arrived.iter().any(|a| a == sha)))
            })
        };
        let mut turns = self.turns.borrow_mut();
        for turn in turns.iter_mut() {
            if gained(turn) {
                turn.rev += 1;
                turn.cache = None;
            }
        }
        if let Some(turn) = self.in_flight.borrow_mut().as_mut()
            && gained(turn)
        {
            turn.rev += 1;
            turn.cache = None;
        }
    }
    /// The scroll position to persist when this session is left: the sticky
    /// bottom flag plus, when released from the bottom, the content anchor
    /// the viewport top was last held at (from the most recent frame).
    pub fn scroll_save(&self) -> StoredScroll {
        let scroll = self.scroll.borrow();
        StoredScroll {
            sticky: scroll.sticky_bottom,
            anchor: scroll
                .anchor
                .map(|(turn, row)| (turn as u64, u64::from(row))),
        }
    }

    /// Whether a chat selection is live.
    pub fn has_selection(&self) -> bool {
        self.selection.borrow().is_some()
    }

    /// Text of the active chat selection, copied on demand; `None` when no
    /// selection is live. Fully covered logical rows copy clean logical
    /// text (gutterless code, decorated tool rows); boundary rows copy the
    /// visual fragment the pixels show.
    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = (*self.selection.borrow()).and_then(|r| r.ordered())?;
        let width = self.width.get();
        if width == 0 {
            return None;
        }
        let last = self.turn_count().saturating_sub(1);
        if start.turn > last {
            return None;
        }
        let end_turn = end.turn.min(last);

        let mut out: Vec<Option<String>> = Vec::new();
        let mut group: Option<CopyGroup> = None;
        for turn in start.turn..=end_turn {
            let turn_h = self.turn_height(turn, width);
            if turn_h == 0 {
                continue;
            }
            let lo = if turn == start.turn {
                start.row.min(turn_h - 1)
            } else {
                0
            };
            let hi = if turn == end_turn {
                end.row.min(turn_h - 1)
            } else {
                turn_h - 1
            };
            if lo > hi {
                continue;
            }
            for row in lo..=hi {
                let hit = self.with_turn(turn, |slot| {
                    let cache = slot.cache.as_ref()?;
                    for (seg_idx, seg) in cache.segs.iter().enumerate() {
                        if row >= seg.start && row < seg.start + seg.height {
                            return seg
                                .segment
                                .locate_row(row - seg.start, width)
                                .map(|resolved| (seg_idx, resolved));
                        }
                    }
                    None
                });
                let from = (turn == start.turn && row == start.row).then_some(start.col);
                let to = (turn == end_turn && row == end.row).then_some(end.col);
                let hit = hit.flatten();
                let cols = hit.as_ref().map(|(_, r)| normalize_cols(r, from, to));
                match hit {
                    Some((seg_idx, resolved)) => {
                        let key = (turn, seg_idx, resolved.source_row);
                        let bounds = cols.expect("resolved row carries normalized bounds");
                        match &mut group {
                            Some(g) if g.key == key => g.wraps.push((resolved.wrap_index, bounds)),
                            _ => {
                                if let Some(done) = group.take() {
                                    done.flush(&mut out);
                                }
                                group = Some(CopyGroup {
                                    key,
                                    wraps: vec![(resolved.wrap_index, bounds)],
                                    resolved,
                                });
                            }
                        }
                    }
                    None => {
                        if let Some(done) = group.take() {
                            done.flush(&mut out);
                        }
                        out.push(None);
                    }
                }
            }
        }
        if let Some(done) = group.take() {
            done.flush(&mut out);
        }

        let mut rows: Vec<String> = Vec::new();
        let mut blanks = 0usize;
        for entry in out {
            match entry {
                Some(text) => {
                    for _ in 0..blanks {
                        rows.push(String::new());
                    }
                    blanks = 0;
                    rows.push(text);
                }
                None => blanks += 1,
            }
        }
        if rows.is_empty() {
            None
        } else {
            Some(rows.join("\n"))
        }
    }

    /// Copy-on-select hook: the selection's text once, right after a drag
    /// finalized it, then cleared.
    pub fn take_pending_copy(&self) -> Option<String> {
        if !self.pending_copy.replace(false) {
            return None;
        }
        self.selected_text()
    }

    fn in_history(&self, column: u16, row: u16) -> bool {
        let rect = self.history_rect.get();
        rect.width > 0
            && rect.height > 0
            && column >= rect.x
            && column < rect.x + rect.width
            && row >= rect.y
            && row < rect.y + rect.height
    }

    /// The block span of the focused block in content-space rows (turn offset
    /// plus the block's span inside the turn), if the turn is rendered and the
    /// block exists.
    fn focused_block_span(
        &self,
        turns: &[TurnData],
        in_flight: &Option<TurnData>,
        steered: &[TurnData],
        heights: &[u32],
        turns_len: usize,
        addr: BlockAddr,
    ) -> Option<(u32, u32)> {
        let cache = if addr.turn < turns_len {
            turns.get(addr.turn).and_then(|slot| slot.cache())
        } else if addr.turn == turns_len {
            in_flight.as_ref().and_then(|slot| slot.cache())
        } else {
            steered
                .get(addr.turn.checked_sub(turns_len + 1)?)
                .and_then(|slot| slot.cache())
        }?;
        let span = cache.block_spans.get(addr.block)?;
        let turn_y: u32 = heights.iter().take(addr.turn).sum();
        Some((turn_y + span.start, turn_y + span.end))
    }

    /// Take the block a mouse click landed on, so the session can shift focus
    /// to it.
    pub fn take_pending_focus(&self) -> Option<BlockAddr> {
        self.pending_focus.take()
    }

    /// Turn indices in content order: committed turns, the in-flight turn,
    /// then the steered queue — the same addressing as [`Chat::with_turn`].
    fn ordered_turn_indices(&self) -> Vec<usize> {
        let turns_len = self.turns.borrow().len();
        let in_flight = self.in_flight.borrow().is_some();
        let steered_len = self.steered.borrow().len();
        let mut indices: Vec<usize> = (0..turns_len).collect();
        if in_flight {
            indices.push(turns_len);
        }
        indices.extend((0..steered_len).map(|i| turns_len + 1 + i));
        indices
    }

    /// How many blocks the addressed turn holds; lazy committed turns are
    /// materialized on demand.
    fn block_count_at(&mut self, turn_idx: usize) -> usize {
        let turns_len = self.turns.borrow().len();
        if turn_idx < turns_len {
            if self
                .turns
                .borrow()
                .get(turn_idx)
                .is_some_and(|slot| slot.blocks.is_none())
            {
                self.ensure_materialized(turn_idx);
            }
            return self
                .turns
                .borrow()
                .get(turn_idx)
                .and_then(|turn| turn.blocks.as_ref())
                .map_or(0, Vec::len);
        }
        if turn_idx == turns_len {
            return self
                .in_flight
                .borrow()
                .as_ref()
                .and_then(|turn| turn.blocks.as_ref())
                .map_or(0, Vec::len);
        }
        let Some(idx) = turn_idx.checked_sub(turns_len + 1) else {
            return 0;
        };
        self.steered
            .borrow()
            .get(idx)
            .and_then(|turn| turn.blocks.as_ref())
            .map_or(0, Vec::len)
    }

    /// The last block of the newest turn, for shifting focus from the prompt
    /// input into the chat. `None` when the chat holds no blocks.
    pub fn focus_last_block(&mut self) -> Option<BlockAddr> {
        for turn in self.ordered_turn_indices().into_iter().rev() {
            let count = self.block_count_at(turn);
            if count > 0 {
                return Some(BlockAddr {
                    turn,
                    block: count - 1,
                });
            }
        }
        None
    }

    /// The first block of the oldest turn, for jumping to the top of the chat
    /// (`g`). `None` when the chat holds no blocks.
    pub fn focus_first_block(&mut self) -> Option<BlockAddr> {
        for turn in self.ordered_turn_indices() {
            if self.block_count_at(turn) > 0 {
                return Some(BlockAddr { turn, block: 0 });
            }
        }
        None
    }

    /// The block before `addr` in content order, crossing turn boundaries.
    pub fn focus_prev_block(&mut self, addr: BlockAddr) -> Option<BlockAddr> {
        let count = self.block_count_at(addr.turn);
        if count > 0 && addr.block > 0 {
            return Some(BlockAddr {
                turn: addr.turn,
                block: addr.block.min(count) - 1,
            });
        }
        for turn in self.ordered_turn_indices().into_iter().rev() {
            if turn >= addr.turn {
                continue;
            }
            let count = self.block_count_at(turn);
            if count > 0 {
                return Some(BlockAddr {
                    turn,
                    block: count - 1,
                });
            }
        }
        None
    }

    /// The block after `addr` in content order, crossing turn boundaries.
    pub fn focus_next_block(&mut self, addr: BlockAddr) -> Option<BlockAddr> {
        let count = self.block_count_at(addr.turn);
        if addr.block + 1 < count {
            return Some(BlockAddr {
                turn: addr.turn,
                block: addr.block + 1,
            });
        }
        for turn in self.ordered_turn_indices() {
            if turn <= addr.turn {
                continue;
            }
            if self.block_count_at(turn) > 0 {
                return Some(BlockAddr { turn, block: 0 });
            }
        }
        None
    }

    /// Whether the addressed block still exists. A lazy committed turn is
    /// treated as holding it (its blocks are not materialized yet), so a
    /// focus pointing into one is kept rather than dropped on a transient.
    pub fn has_block(&self, addr: BlockAddr) -> bool {
        let turns_len = self.turns.borrow().len();
        if addr.turn < turns_len {
            let turns = self.turns.borrow();
            return turns
                .get(addr.turn)
                .is_some_and(|turn| match turn.blocks.as_ref() {
                    Some(blocks) => addr.block < blocks.len(),
                    None => true,
                });
        }
        if addr.turn == turns_len {
            return self.in_flight.borrow().as_ref().is_some_and(|turn| {
                turn.blocks
                    .as_ref()
                    .is_some_and(|blocks| addr.block < blocks.len())
            });
        }
        let Some(idx) = addr.turn.checked_sub(turns_len + 1) else {
            return false;
        };
        self.steered.borrow().get(idx).is_some_and(|turn| {
            turn.blocks
                .as_ref()
                .is_some_and(|blocks| addr.block < blocks.len())
        })
    }

    /// Scroll the chat just enough to bring the focused block fully into the
    /// viewport, keeping the current viewport when it is already visible.
    /// The current content heights of every turn slot (committed, in-flight,
    /// then steered), matching how [`Chat::view`] lays them out.
    fn content_heights(&self, width: u16, env_rev: u64) -> Vec<u32> {
        let turns = self.turns.borrow();
        let mut heights: Vec<u32> = turns
            .iter()
            .map(|slot| slot.height(width, env_rev))
            .collect();
        heights.push(
            self.in_flight
                .borrow()
                .as_ref()
                .map_or(0, |slot| slot.height(width, env_rev)),
        );
        for slot in self.steered.borrow().iter() {
            heights.push(slot.height(width, env_rev));
        }
        heights
    }

    /// The content-space row range of a block with the given turn heights, if
    /// its turn is cached.
    fn block_content_span(&self, heights: &[u32], addr: BlockAddr) -> Option<(u32, u32)> {
        let turns_len = self.turns.borrow().len();
        let span = if addr.turn < turns_len {
            let turns = self.turns.borrow();
            turns
                .get(addr.turn)
                .and_then(|turn| turn.cache())
                .and_then(|cache| cache.block_spans.get(addr.block))
                .copied()?
        } else if addr.turn == turns_len {
            let in_flight = self.in_flight.borrow();
            in_flight
                .as_ref()
                .and_then(|turn| turn.cache())
                .and_then(|cache| cache.block_spans.get(addr.block))
                .copied()?
        } else {
            let steered = self.steered.borrow();
            steered
                .get(addr.turn.checked_sub(turns_len + 1)?)
                .and_then(|turn| turn.cache())
                .and_then(|cache| cache.block_spans.get(addr.block))
                .copied()?
        };
        let turn_y: u32 = heights.iter().take(addr.turn).sum();
        Some((turn_y + span.start, turn_y + span.end))
    }

    /// Ensure the render cache of one turn slot is fresh at `width`.
    fn ensure_cache_at(&self, turn_idx: usize, width: u16, env: &ChatEnv, env_rev: u64) {
        let turns_len = self.turns.borrow().len();
        if turn_idx < turns_len {
            let mut turns = self.turns.borrow_mut();
            if let Some(slot) = turns.get_mut(turn_idx) {
                slot.ensure_cache(
                    turn_idx,
                    width,
                    env,
                    env_rev,
                    TurnFlags {
                        in_flight: false,
                        interrupted_marker: self.interrupted
                            && !self.streaming
                            && turn_idx + 1 == turns_len,
                    },
                );
            }
        } else if turn_idx == turns_len {
            if let Some(slot) = self.in_flight.borrow_mut().as_mut() {
                slot.ensure_cache(
                    turn_idx,
                    width,
                    env,
                    env_rev,
                    TurnFlags {
                        in_flight: true,
                        interrupted_marker: false,
                    },
                );
            }
        } else if let Some(idx) = turn_idx.checked_sub(turns_len + 1)
            && let Some(slot) = self.steered.borrow_mut().get_mut(idx)
        {
            slot.ensure_cache(
                turn_idx,
                width,
                env,
                env_rev,
                TurnFlags {
                    in_flight: false,
                    interrupted_marker: false,
                },
            );
        }
    }

    /// Scroll the chat just enough to bring the focused block fully into the
    /// viewport, keeping the current viewport when it is already visible.
    pub fn scroll_to_block(&mut self, addr: BlockAddr) {
        let width = self.width.get();
        if width == 0 {
            return;
        }
        let turns_len = self.turns.borrow().len();
        if addr.turn < turns_len {
            self.ensure_materialized(addr.turn);
        }
        let env_rev = self.env_rev;
        {
            let env = ChatEnv {
                lsp_diagnostics: &self.lsp_diagnostics,
                rev: self.env_rev,
                media: &self.media,
            };
            self.ensure_cache_at(addr.turn, width, &env, env_rev);
        }
        let viewport = self.viewport.get().max(1);
        let current = self.scroll.borrow().offset;
        // The view re-anchors its top row when materializing the overscan band
        // changes a turn's measured height. Measure the band around the target
        // first — iterating as the measured heights settle — so the anchor
        // restore lands on the offset we asked for instead of drifting the
        // focused block back out of view.
        for _ in 0..3 {
            let heights = self.content_heights(width, env_rev);
            let total: u32 = heights.iter().sum();
            let max_scroll = total.saturating_sub(viewport);
            let Some((start, end)) = self.block_content_span(&heights, addr) else {
                return;
            };
            let desired = if start < current {
                start.min(max_scroll)
            } else if end > current + viewport {
                end.saturating_sub(viewport).min(max_scroll)
            } else {
                current.min(max_scroll)
            };
            let lo = desired.saturating_sub(viewport);
            let hi = desired.saturating_add(viewport.saturating_mul(2));
            let mut y = 0u32;
            let mut window = Vec::new();
            for (i, h) in heights.iter().enumerate() {
                if y.saturating_add(*h) > lo && y < hi {
                    window.push(i);
                }
                y = y.saturating_add(*h);
            }
            for &i in &window {
                if i < turns_len
                    && self
                        .turns
                        .borrow()
                        .get(i)
                        .is_some_and(|slot| slot.blocks.is_none())
                {
                    self.ensure_materialized(i);
                }
            }
            {
                let env = ChatEnv {
                    lsp_diagnostics: &self.lsp_diagnostics,
                    rev: self.env_rev,
                    media: &self.media,
                };
                for &i in &window {
                    self.ensure_cache_at(i, width, &env, env_rev);
                }
            }
        }
        let heights = self.content_heights(width, env_rev);
        let total: u32 = heights.iter().sum();
        let max_scroll = total.saturating_sub(viewport);
        let Some((start, end)) = self.block_content_span(&heights, addr) else {
            return;
        };
        let desired = if start < current {
            start.min(max_scroll)
        } else if end > current + viewport {
            end.saturating_sub(viewport).min(max_scroll)
        } else {
            current.min(max_scroll)
        };
        let mut scroll = self.scroll.borrow_mut();
        let before = scroll.offset;
        scroll.offset = desired;
        if scroll.offset != before {
            scroll.touch();
        }
        scroll.sticky_bottom = scroll.offset >= max_scroll;
    }

    fn handle_click(&mut self, column: u16, row: u16) {
        if !self.in_history(column, row) {
            return;
        }
        let rect = self.history_rect.get();
        let content_y = self.scroll.borrow().offset + u32::from(row - rect.y);
        let width = self.width.get();
        let env_rev = self.env_rev;
        let turns_len = self.turns.borrow().len();
        let mut start = 0u32;
        let mut target: Option<(BlockAddr, HitKind)> = None;
        let mut focus_target: Option<BlockAddr> = None;
        {
            let turns = self.turns.borrow();
            for (i, slot) in turns.iter().enumerate() {
                let h = slot.height(width, env_rev);
                if content_y < start + h {
                    if let Some(cache) = slot.cache() {
                        let local = content_y - start;
                        target = cache
                            .hits
                            .iter()
                            .find(|region| local >= region.start && local < region.end)
                            .map(|region| (region.addr, region.kind));
                        focus_target = cache
                            .block_spans
                            .iter()
                            .position(|span| local >= span.start && local < span.end)
                            .map(|block| BlockAddr { turn: i, block });
                    }
                    break;
                }
                start += h;
            }
        }
        if target.is_none() && focus_target.is_none() {
            let in_flight = self.in_flight.borrow();
            if let Some(turn) = in_flight.as_ref() {
                let h = turn.height(width, env_rev);
                if content_y < start + h
                    && let Some(cache) = turn.cache()
                {
                    let local = content_y - start;
                    target = cache
                        .hits
                        .iter()
                        .find(|region| local >= region.start && local < region.end)
                        .map(|region| (region.addr, region.kind));
                    focus_target = cache
                        .block_spans
                        .iter()
                        .position(|span| local >= span.start && local < span.end)
                        .map(|block| BlockAddr {
                            turn: turns_len,
                            block,
                        });
                }
            }
        }
        if target.is_none() && focus_target.is_none() {
            let in_flight_h = self
                .in_flight
                .borrow()
                .as_ref()
                .map_or(0, |turn| turn.height(width, env_rev));
            start += in_flight_h;
            let steered = self.steered.borrow();
            for (i, turn) in steered.iter().enumerate() {
                let h = turn.height(width, env_rev);
                if content_y < start + h {
                    if let Some(cache) = turn.cache() {
                        let local = content_y - start;
                        target = cache
                            .hits
                            .iter()
                            .find(|region| local >= region.start && local < region.end)
                            .map(|region| (region.addr, region.kind));
                        focus_target = cache
                            .block_spans
                            .iter()
                            .position(|span| local >= span.start && local < span.end)
                            .map(|block| BlockAddr {
                                turn: turns_len + 1 + i,
                                block,
                            });
                    }
                    break;
                }
                start += h;
            }
        }
        if let Some(addr) = focus_target.or_else(|| target.as_ref().map(|(addr, _)| *addr)) {
            self.pending_focus.set(Some(addr));
        }
        if let Some((addr, kind)) = target {
            match kind {
                // A click on an image region opens the media viewer at that
                // image; the session drains it into the open effect.
                HitKind::Media(slot) => {
                    self.clear_selection();
                    self.pending_media_open.set(Some((addr.turn, slot)));
                }
                HitKind::Body => self.toggle_block(addr),
                HitKind::Title => self.toggle_title(addr),
                HitKind::Code => self.toggle_code(addr),
            }
        }
    }

    /// Whether the block at `addr` is a subagent block (materializing its
    /// turn first when it is a lazy stored one).
    fn block_is_subagent(&mut self, addr: BlockAddr) -> bool {
        let turns_len = self.turns.borrow().len();
        if addr.turn > turns_len {
            return false;
        }
        if addr.turn == turns_len {
            return self.in_flight.borrow().as_ref().is_some_and(|turn| {
                turn.blocks
                    .as_deref()
                    .and_then(|blocks| blocks.get(addr.block))
                    .is_some_and(Block::is_subagent)
            });
        }
        self.ensure_materialized(addr.turn);
        self.turns.borrow()[addr.turn]
            .blocks
            .as_ref()
            .and_then(|blocks| blocks.get(addr.block))
            .is_some_and(Block::is_subagent)
    }

    fn toggle_block(&mut self, addr: BlockAddr) {
        self.toggle_at(addr, BlockMessage::Toggle);
    }

    /// Toggle the body rows of the block keyboard focus sits on (Enter on a
    /// focused chat block).
    pub fn toggle_focused(&mut self, addr: BlockAddr) {
        self.toggle_block(addr);
    }

    /// Toggle a tool header's title lines (its own control, for a `run_shell`
    /// command past the collapse cap) instead of its body.
    fn toggle_title(&mut self, addr: BlockAddr) {
        self.toggle_at(addr, BlockMessage::ToggleTitle);
    }

    /// Toggle a tool's code listing (its own control, for a `codemode` script
    /// past the collapse cap) instead of its output.
    fn toggle_code(&mut self, addr: BlockAddr) {
        self.toggle_at(addr, BlockMessage::ToggleCode);
    }

    /// Apply a toggle to the addressed block — in a committed turn or the
    /// in-flight one — record the resulting expansion in the matching side-set
    /// so an evicted turn materializes back in the state the user left it in,
    /// and refresh the turn's layout estimate.
    fn toggle_at(&mut self, addr: BlockAddr, msg: BlockMessage) {
        // A subagent block has no inline body: expanding it opens the drawer
        // with the subagent's own chat.
        if matches!(msg, BlockMessage::Toggle) && self.block_is_subagent(addr) {
            self.open_drawer(addr);
            return;
        }
        self.clear_selection();
        let axis = match msg {
            BlockMessage::ToggleTitle => Axis::Title,
            BlockMessage::ToggleCode => Axis::Code,
            _ => Axis::Body,
        };
        let turns_len = self.turns.borrow().len();
        if addr.turn > turns_len {
            return;
        }
        let live = addr.turn == turns_len;
        if !live {
            self.ensure_materialized(addr.turn);
        }
        let mut turns = self.turns.borrow_mut();
        let mut in_flight = self.in_flight.borrow_mut();
        let Some(turn) = (if live {
            in_flight.as_mut()
        } else {
            turns.get_mut(addr.turn)
        }) else {
            return;
        };
        let changed = turn
            .blocks
            .as_mut()
            .and_then(|blocks| blocks.get_mut(addr.block))
            .is_some_and(|block| block.update(msg));
        if !changed {
            return;
        }
        let expanded = turn
            .blocks
            .as_ref()
            .and_then(|blocks| blocks.get(addr.block))
            .is_some_and(|block| match axis {
                Axis::Title => block.is_title_expanded(),
                Axis::Code => block.is_code_expanded(),
                Axis::Body => block.is_expanded(),
            });
        // The code axis defaults to expanded, so its set records collapsing.
        let set = match axis {
            Axis::Title => &mut self.title_toggled,
            Axis::Code => &mut self.code_collapsed,
            Axis::Body => &mut self.toggled,
        };
        let present = if axis == Axis::Code {
            !expanded
        } else {
            expanded
        };
        if present {
            set.insert((addr.turn, addr.block));
        } else {
            set.remove(&(addr.turn, addr.block));
        }
        turn.rev += 1;
        turn.refresh_est(
            !live && self.interrupted && !self.streaming && addr.turn + 1 == turns_len,
        );
    }

    /// Ctrl+O: open the newest subagent spawn's drawer — or, with no subagent
    /// in the chat, expand the last tool block's body.
    fn toggle_last_tool(&mut self) {
        if let Some(addr) = self.newest_block(|block| block.is_subagent()) {
            self.open_drawer(addr);
            return;
        }
        if let Some(addr) = self.newest_block(|block| block.is_tool()) {
            self.toggle_block(addr);
        }
    }

    /// The newest block matching `pick`: in the in-flight turn first, then the
    /// committed turns from the end (lazy turns are materialized on the way).
    fn newest_block(&mut self, pick: impl Fn(&Block) -> bool) -> Option<BlockAddr> {
        let turns_len = self.turns.borrow().len();
        let in_flight = self.in_flight.borrow().as_ref().and_then(|turn| {
            turn.blocks
                .as_ref()
                .and_then(|blocks| blocks.iter().rposition(&pick))
        });
        if let Some(block) = in_flight {
            return Some(BlockAddr {
                turn: turns_len,
                block,
            });
        }
        for turn_idx in (0..turns_len).rev() {
            {
                let turns = self.turns.borrow();
                let slot = &turns[turn_idx];
                if slot.blocks.is_none() && slot.est.tool_count == 0 {
                    continue;
                }
            }
            self.ensure_materialized(turn_idx);
            let found = self.turns.borrow()[turn_idx]
                .blocks
                .as_ref()
                .and_then(|blocks| blocks.iter().rposition(&pick));
            if let Some(block) = found {
                return Some(BlockAddr {
                    turn: turn_idx,
                    block,
                });
            }
        }
        None
    }

    /// Evict rendered state for turns far outside the viewport: lazy-backed
    /// turns drop their block models too (re-materializable from the stored
    /// session); live turns keep blocks but drop the render cache.
    fn evict(&self, turns: &mut [TurnData], scroll_y: u32, viewport: u32) {
        let margin = 3 * viewport.max(1);
        let lo = scroll_y.saturating_sub(margin);
        let hi = scroll_y + viewport + margin;
        let width = self.width.get();
        let env_rev = self.env_rev;
        let mut y = 0u32;
        for (i, slot) in turns.iter_mut().enumerate() {
            let h = slot.height(width, env_rev);
            if y + h <= lo || y >= hi {
                if i < self.stored_len {
                    slot.blocks = None;
                }
                slot.cache = None;
            }
            y += h;
        }
    }

    fn render_scrollbar(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        scroll_y: u32,
        content_height: u32,
    ) {
        let Some(bar_area) = bar_area(area, content_height) else {
            return;
        };
        if !self.bar_visible() {
            return;
        }
        let mut state = bar_state(u32::from(area.height), content_height, scroll_y);
        frame.render_stateful_widget(chat_scrollbar(), bar_area, &mut state);
    }

    /// Whether the bar paints this frame: while the thumb is held or a track
    /// press is repeating, while the pointer hovers its gutter, and for
    /// [`BAR_IDLE`] after the last scroll. Time-driven, so the render loop
    /// wakes on [`Chat::scrollbar_wake`] for the fade itself.
    fn bar_visible(&self) -> bool {
        self.bar_hovered() || self.scroll.borrow().bar_awake()
    }

    /// Whether the pointer is over the bar's gutter column, with something to
    /// scroll — hovering a column with no bar reveals nothing.
    fn bar_hovered(&self) -> bool {
        let rect = self.history_rect.get();
        bar_area(rect, self.total_height.get()).is_some()
            && self
                .pointer
                .get()
                .is_some_and(|(column, row)| Self::in_gutter(rect, column, row))
    }

    /// How long until the scrollbar's next timed event, for the render loop's
    /// wake: the next repeat of a held track press, or the idle fade once
    /// nothing is held. `None` when the loop can stay asleep — already hidden,
    /// held mid-drag, hovered (the bar stays up while the pointer is on it),
    /// or nothing to hide.
    pub fn scrollbar_wake(&self) -> Option<Duration> {
        let scroll = self.scroll.borrow();
        if let Some(hold) = scroll.bar_hold {
            return Some(hold.next.saturating_duration_since(Instant::now()));
        }
        if scroll.bar_grab.is_some() || self.bar_hovered() {
            return None;
        }
        let left = BAR_IDLE.checked_sub(scroll.bar_touched?.elapsed())?;
        bar_area(self.history_rect.get(), self.total_height.get())?;
        (!left.is_zero()).then_some(left)
    }
}

/// The drawer's border title: the subagent's state and a preview of its
/// instruction.
fn drawer_title(subagent: &SubagentBlock) -> String {
    let status = match subagent.status() {
        SubagentStatus::Waiting => "queued",
        SubagentStatus::Running => "running",
        SubagentStatus::Ok => "done",
        SubagentStatus::Failed => "failed",
        SubagentStatus::Killed => "killed",
    };
    format!(" subagent · {status} · {} ", subagent.instruction_preview())
}

/// Rebuild the turns of a stored session: user/system messages become their
/// single blocks, assistant messages assemble reasoning and text runs at the
/// tool-call positions they streamed at (`after_tool`), the summary marker,
/// and the tool blocks in record order.
fn materialize_blocks(session: &shuvarie_core::Session, idx: usize) -> Vec<Block> {
    let message = &session.messages[idx];
    let mut blocks = Vec::new();
    match message.role {
        Role::User => {
            blocks.push(Block::User(UserPrompt::new(message.content.clone())));
            if let Some(media_block) = MediaBlock::new(message.attachments.clone()) {
                blocks.push(Block::Media(Box::new(media_block)));
            }
        }
        Role::System => blocks.push(Block::System(SystemText::new(message.content.clone()))),
        Role::Assistant => {
            let segments: &[ReasoningSegment] = session
                .reasoning
                .get(&(idx as u64))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let text_runs: &[TextSegment] = session
                .text_segments
                .get(&(idx as u64))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let mut seg_i = 0usize;
            let drain_reasoning =
                |blocks: &mut Vec<Block>, seg_i: &mut usize, tools_done: usize| {
                    while let Some(seg) = segments.get(*seg_i)
                        && (seg.after_tool as usize) <= tools_done
                    {
                        blocks.push(Block::Reasoning(ReasoningBlock::finished(
                            seg.text.clone(),
                            seg.duration_ms,
                        )));
                        *seg_i += 1;
                    }
                };
            let mut run_i = 0usize;
            let drain_text = |blocks: &mut Vec<Block>, run_i: &mut usize, tools_done: usize| {
                while let Some(run) = text_runs.get(*run_i)
                    && (run.after_tool as usize) <= tools_done
                {
                    if !run.text.is_empty() {
                        blocks.push(Block::Text(TextBlock::new(run.text.clone())));
                    }
                    *run_i += 1;
                }
            };
            drain_reasoning(&mut blocks, &mut seg_i, 0);
            drain_text(&mut blocks, &mut run_i, 0);
            if session.summaries.contains(&(idx as u64)) {
                blocks.push(Block::Summary);
            }
            for (count, record) in session
                .tool_records
                .iter()
                .filter(|record| record.message_seq as usize == idx)
                .enumerate()
            {
                if record.name == shuvarie_llm::SUBAGENT_TOOL_NAME {
                    blocks.push(Block::Subagent(Box::new(SubagentBlock::from_record(
                        record,
                    ))));
                } else {
                    blocks.push(Block::Tool(Box::new(ToolBlock::from_record(record))));
                }
                drain_reasoning(&mut blocks, &mut seg_i, count + 1);
                drain_text(&mut blocks, &mut run_i, count + 1);
            }
            drain_reasoning(&mut blocks, &mut seg_i, usize::MAX);
            drain_text(&mut blocks, &mut run_i, usize::MAX);
            if text_runs.is_empty() && !message.content.is_empty() {
                blocks.push(Block::Text(TextBlock::new(message.content.clone())));
            }
        }
    }
    blocks
}

/// Precompute the lazy-turn height estimates of a stored session in one pass:
/// tool records are grouped per message so the walk stays linear.
fn build_turn_ests(session: &shuvarie_core::Session, interrupted: bool) -> Vec<TurnEst> {
    let mut by_msg: BTreeMap<u64, Vec<&ToolRecord>> = BTreeMap::new();
    for record in &session.tool_records {
        by_msg.entry(record.message_seq).or_default().push(record);
    }
    let last = session.messages.len().saturating_sub(1);
    session
        .messages
        .iter()
        .enumerate()
        .map(|(idx, message)| {
            let tools: Vec<&ToolRecord> = by_msg.get(&(idx as u64)).cloned().unwrap_or_default();
            let reasoning_count = session.reasoning.get(&(idx as u64)).map_or(0, Vec::len);
            let text_runs: &[TextSegment] = session
                .text_segments
                .get(&(idx as u64))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let summary = session.summaries.contains(&(idx as u64));
            let mut est = TurnEst::from_session_parts(
                message.role,
                &message.content,
                &tools,
                reasoning_count,
                text_runs,
                summary,
                interrupted && idx == last && message.role == Role::Assistant,
                session.message_meta.get(&(idx as u64)),
            );
            add_media_est(&mut est, &message.attachments);
            est
        })
        .collect()
}

/// Fold a user message's attachment strip into a lazy turn's estimate,
/// mirroring [`MediaBlock::est`] (chip rows; the real heights replace them
/// once the turn materializes and measures).
fn add_media_est(est: &mut TurnEst, attachments: &[shuvarie_llm::Attachment]) {
    if attachments.is_empty() {
        return;
    }
    est.padding_rows += 2;
    for attachment in attachments {
        est.deco_rows += match attachment.kind {
            AttachmentKind::Image => CHIP_ROWS,
            AttachmentKind::Document => 1,
        };
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use shuvarie_core::tool_record::ToolRecord;

    use crate::tui::session::blocks::ReasoningMessage;
    use crate::tui::session::segment::{BLOCK_PADDING, TEXT_PADDING};
    use crate::tui::session::virtualizer::render_turn_cache;

    fn header_text(block: &Block) -> String {
        let Block::Reasoning(reasoning) = block else {
            panic!("not a reasoning block");
        };
        reasoning
            .view(80)
            .first()
            .and_then(|segment| segment.flattened().into_iter().next())
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.clone())
                    .collect::<String>()
            })
            .unwrap_or_default()
    }

    fn block_tags(blocks: &[Block]) -> Vec<&'static str> {
        blocks
            .iter()
            .map(|block| match block {
                Block::Reasoning(_) => "R",
                Block::Tool(_) => "T",
                Block::Text(_) => "X",
                Block::User(_) => "U",
                _ => "?",
            })
            .collect()
    }

    fn tool_record(seq: u64) -> ToolRecord {
        ToolRecord {
            name: "read_file".to_string(),
            args_json: "{}".to_string(),
            output: String::new(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 1,
            message_seq: seq,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: Vec::new(),
        }
    }

    pub(in crate::tui::session) fn draw(
        chat: &Chat,
        width: u16,
        height: u16,
    ) -> ratatui::buffer::Buffer {
        draw_at(chat, Rect::new(0, 0, width, height))
    }

    fn draw_at(chat: &Chat, area: Rect) -> ratatui::buffer::Buffer {
        draw_focused_at(chat, area, None)
    }

    fn draw_focused_at(
        chat: &Chat,
        area: Rect,
        focused: Option<BlockAddr>,
    ) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(
            area.x.saturating_add(area.width),
            area.y.saturating_add(area.height),
        );
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| chat.view(frame, area, focused))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    pub(in crate::tui::session) fn render_turn_lines(
        chat: &Chat,
        turn_idx: Option<usize>,
        width: u16,
    ) -> Option<String> {
        let diags = BTreeMap::new();
        let env = ChatEnv {
            lsp_diagnostics: &diags,
            rev: 0,
            media: &chat.media,
        };
        let cache = match turn_idx {
            Some(idx) => {
                let turns = chat.turns.borrow();
                let slot = turns.get(idx)?;
                render_turn_cache(
                    slot,
                    idx,
                    TurnFlags {
                        in_flight: false,
                        interrupted_marker: false,
                    },
                    width,
                    &env,
                    0,
                )?
            }
            None => {
                let turn = chat.in_flight.borrow();
                let turn = turn.as_ref()?;
                render_turn_cache(
                    turn,
                    chat.turns.borrow().len(),
                    TurnFlags {
                        in_flight: true,
                        interrupted_marker: false,
                    },
                    width,
                    &env,
                    0,
                )?
            }
        };
        Some(
            cache
                .segs
                .iter()
                .flat_map(|seg| {
                    seg.segment
                        .flattened()
                        .iter()
                        .map(|line| {
                            line.spans
                                .iter()
                                .map(|span| span.content.clone())
                                .collect::<String>()
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    #[test]
    fn tool_only_note_renders_only_after_turn_ends() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::ReasoningReceived {
            content: "hmm".into(),
        });
        let thinking = render_turn_lines(&chat, None, 80).unwrap();
        assert!(thinking.contains("Thinking..."));
        assert!(
            !thinking.contains("(Working...)"),
            "no working placeholder while thinking"
        );

        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        let tool_only = render_turn_lines(&chat, None, 80).unwrap();
        assert!(
            !tool_only.contains("(Working...)"),
            "no working placeholder during the turn"
        );
        assert!(
            !tool_only.contains("tool output only"),
            "the tool-only note waits for the turn to end"
        );

        chat.update(ChatMessage::StreamDone);
        let done = render_turn_lines(&chat, Some(0), 80).unwrap();
        assert!(done.contains("(tool output only — no text reply)"));
    }

    #[test]
    fn thinking_header_shows_spinner_then_thought() {
        let block = ReasoningBlock::new("hmm");
        let thinking = header_text(&Block::Reasoning(block));
        assert!(thinking.contains("Thinking..."), "header: {thinking}");
        assert!(!thinking.contains("Thought"));

        let mut block = ReasoningBlock::new("hmm");
        assert!(block.update(ReasoningMessage::Finish));
        let done = header_text(&Block::Reasoning(block));
        assert!(done.contains("Thought"), "header: {done}");

        let done = header_text(&Block::Reasoning(ReasoningBlock::finished("hmm", 0)));
        assert!(done.contains("Thought"), "reloaded header: {done}");

        let done = header_text(&Block::Reasoning(ReasoningBlock::finished("hmm", 10_300)));
        assert!(done.contains("Thought 10.3s"), "reloaded header: {done}");
    }

    #[test]
    fn text_and_tools_finish_thinking() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::ReasoningReceived {
            content: "first".into(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "answer".into(),
        });
        let inspect = |chat: &Chat| {
            let in_flight = chat.in_flight.borrow();
            let blocks = in_flight.as_ref().unwrap().blocks.as_deref().unwrap();
            let headers: Vec<String> = blocks
                .iter()
                .filter(|block| matches!(block, Block::Reasoning(_)))
                .map(header_text)
                .collect();
            (block_tags(blocks), headers)
        };
        let (tags, headers) = inspect(&chat);
        assert_eq!(tags, vec!["R", "X"]);
        assert!(headers[0].contains("Thought"));

        chat.update(ChatMessage::ReasoningReceived {
            content: "more".into(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ReasoningReceived {
            content: "again".into(),
        });
        let (tags, headers) = inspect(&chat);
        assert_eq!(tags, vec!["R", "X", "R", "T", "R"]);
        assert!(headers[0].contains("Thought"));
        assert!(headers[1].contains("Thought"));
        assert!(headers[2].contains("Thinking..."));
    }

    fn media_png(width: u32, height: u32) -> Vec<u8> {
        use image::ImageEncoder;
        let img = image::ImageBuffer::from_fn(width, height, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, 80])
        });
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(std::io::Cursor::new(&mut out))
            .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    fn image_attachment(sha: &str) -> shuvarie_llm::Attachment {
        shuvarie_llm::Attachment {
            kind: shuvarie_llm::AttachmentKind::Image,
            name: "shot.png".into(),
            media_type: "image/png".into(),
            size: 4096,
            sha256: sha.into(),
        }
    }

    #[test]
    fn turn_with_attachments_requests_then_paints_media() {
        let mut chat = Chat::new();
        let attachment = image_attachment("sha_media");
        let mut turn = TurnData::new(Role::User);
        let mut blocks = vec![Block::User(UserPrompt::new("see this"))];
        if let Some(media_block) = MediaBlock::new(vec![attachment.clone()]) {
            blocks.push(Block::Media(Box::new(media_block)));
        }
        turn.set_blocks(blocks, false);
        chat.turns.borrow_mut().push(turn);
        chat.request_media(std::iter::once("sha_media"));

        assert_eq!(
            chat.take_media_requests(),
            vec!["sha_media".to_string()],
            "the unloaded image is requested"
        );
        assert_eq!(
            chat.take_media_requests(),
            Vec::<String>::new(),
            "draining empties the queue"
        );

        let unloaded = render_turn_lines(&chat, Some(0), 60).unwrap();
        assert!(
            unloaded.contains("shot.png") && unloaded.contains("not loaded"),
            "the unloaded chip shows: {unloaded:?}"
        );
        let unloaded_rows = unloaded.lines().count();

        chat.update(ChatMessage::MediaArrived {
            items: vec![(
                "sha_media".into(),
                Some(MediaBytes(media_png(48, 24).into())),
            )],
        });
        // The between-frames executor pass fills the entry paint reads; the
        // helper renders at width 60 without view(), so the key is set here.
        chat.width.set(60);
        chat.ensure_media_renders();
        let loaded = render_turn_lines(&chat, Some(0), 60).unwrap();
        assert!(
            loaded.lines().count() > unloaded_rows,
            "the real image adds rows over the chip"
        );
        assert!(
            !loaded.contains("not loaded"),
            "the chip is gone: {loaded:?}"
        );
    }

    #[test]
    fn begin_user_turn_carries_attachments_into_blocks() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "describe".into(),
            attachments: vec![
                image_attachment("sha_img"),
                shuvarie_llm::Attachment {
                    kind: shuvarie_llm::AttachmentKind::Document,
                    name: "plan.csv".into(),
                    media_type: "text/csv".into(),
                    size: 99,
                    sha256: "sha_doc".into(),
                },
            ],
        });
        let requests = chat.take_media_requests();
        assert_eq!(
            requests,
            vec!["sha_img".to_string()],
            "only images request media"
        );
        let lines = render_turn_lines(&chat, Some(0), 60).unwrap();
        assert!(
            lines.contains("plan.csv"),
            "document chip renders: {lines:?}"
        );
        assert!(
            lines.contains("shot.png"),
            "the image slot renders (unloaded chip): {lines:?}"
        );
    }

    #[test]
    fn lazy_user_est_folds_attachment_rows() {
        let mut session = shuvarie_core::Session::new();
        session.push_user_with(
            "describe",
            vec![image_attachment("a"), image_attachment("b")],
        );
        let ests = build_turn_ests(&session, false);
        assert_eq!(ests.len(), 1);
        let plain = TurnEst::default();
        assert!(
            ests[0].height(80) >= plain.height(80) + 4,
            "two images est as two chip rows + strip padding"
        );
    }

    #[test]
    fn commit_done_keeps_running_subagent_and_its_inner_tool() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::SubagentStarted {
            instruction: "find it".into(),
            call_id: Some("w1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({"path": "x"}),
            parent: Some("w1".into()),
            call_id: Some("t1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::StreamDone);
        assert!(chat.in_flight.borrow().is_none());
        let turns = chat.turns.borrow();
        let blocks = turns.last().unwrap().blocks.as_deref().unwrap();
        assert_eq!(blocks.len(), 1, "the subagent is the one main-chat block");
        let Block::Subagent(subagent) = &blocks[0] else {
            panic!("expected a subagent block");
        };
        assert!(subagent.is_running(), "the spawn is still running");
        assert_eq!(subagent.inner_len(), 1, "its inner tool is in its own chat");
    }

    #[test]
    fn late_tool_started_reopens_in_flight_turn() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::StreamDone);
        assert!(chat.in_flight.borrow().is_none());
        chat.update(ChatMessage::ToolStarted {
            name: "grep".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        assert!(
            chat.in_flight.borrow().is_some(),
            "a late ToolStarted re-created an in-flight turn after commit"
        );
    }

    #[test]
    fn late_tool_finished_finishes_committed_block() {
        // A straggler drained after `StreamDone`: the running block lives in
        // the committed turn and must still be finished there.
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::SubagentStarted {
            instruction: "find it".into(),
            call_id: Some("w1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({"path": "x"}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::StreamDone);
        assert!(chat.has_running_tool_blocks());

        let turns = chat.turns.borrow();
        let rev_before = turns.last().unwrap().rev;
        drop(turns);

        chat.update(ChatMessage::ToolFinished {
            name: "read_file".into(),
            ok: true,
            output: "contents".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 120,
            call_id: None,
        });
        assert!(
            chat.has_running_tool_blocks(),
            "the subagent call itself is still running"
        );
        let turns = chat.turns.borrow();
        let turn = turns.last().unwrap();
        assert!(
            turn.rev > rev_before,
            "committed turn cache must rebuild after a late finish"
        );
        let blocks = turn.blocks.as_deref().unwrap();
        let Block::Tool(tool) = blocks.last().unwrap() else {
            panic!("expected tool block")
        };
        assert!(!tool.is_running());
        assert!(matches!(&blocks[0], Block::Subagent(s) if s.is_running()));
    }

    #[test]
    fn running_committed_block_keeps_wake_armed() {
        // The render loop's spinner wake comes from `has_running_tool_blocks`
        // when `busy` is false, so a committed straggler keeps animating.
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "grep".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        assert!(chat.has_running_tool_blocks());
        chat.update(ChatMessage::StreamDone);
        assert!(chat.has_running_tool_blocks(), "straggler stays armed");
        chat.update(ChatMessage::ToolFinished {
            name: "grep".into(),
            ok: true,
            output: "out".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 5,
            call_id: None,
        });
        assert!(!chat.has_running_tool_blocks());
        chat.update(ChatMessage::ToolFinished {
            name: "grep".into(),
            ok: true,
            output: "out".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 5,
            call_id: None,
        });
        assert!(!chat.has_running_tool_blocks(), "stale finish is a no-op");
    }

    /// rig announces a whole batch's calls at once but only starts as many as the
    /// scene's concurrency allows: the rest open waiting (a still `◇` in place of
    /// the spinner) and take the spinner up when a slot frees.
    #[test]
    fn a_queued_call_leaves_waiting_when_its_turn_comes() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        for (call_id, waiting) in [("c1", false), ("c2", true)] {
            chat.update(ChatMessage::ToolStarted {
                name: "read_file".into(),
                args: serde_json::json!({ "path": call_id }),
                parent: None,
                call_id: Some(call_id.into()),
                waiting,
            });
        }

        let lines = render_turn_lines(&chat, None, 80).unwrap();
        assert_eq!(
            lines.matches('◇').count(),
            1,
            "only the queued call waits: {lines}"
        );
        assert!(
            chat.has_running_tool_blocks(),
            "the call that runs still animates"
        );

        // The batch's first call settles and the queued one takes its slot.
        chat.update(ChatMessage::ToolFinished {
            name: "read_file".into(),
            ok: true,
            output: "one".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 40,
            call_id: Some("c1".into()),
        });
        chat.update(ChatMessage::ToolRunning {
            name: "read_file".into(),
            parent: None,
            call_id: Some("c2".into()),
        });
        let lines = render_turn_lines(&chat, None, 80).unwrap();
        assert!(!lines.contains('◇'), "the promoted call spins: {lines}");
    }

    /// A queued call animates nothing, so it arms no render-loop wake — but the
    /// promotion that starts it (a straggler can land after the turn commits) must
    /// take the spinner up and rebuild the committed turn's cache.
    #[test]
    fn a_late_promotion_rebuilds_the_committed_turn() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::SubagentStarted {
            instruction: "map it".into(),
            call_id: Some("w1".into()),
            waiting: true,
        });
        chat.update(ChatMessage::StreamDone);
        assert!(
            !chat.has_running_tool_blocks(),
            "a queued block does not animate"
        );
        let rev_before = chat.turns.borrow().last().unwrap().rev;

        chat.update(ChatMessage::ToolRunning {
            name: shuvarie_llm::SUBAGENT_TOOL_NAME.into(),
            parent: None,
            call_id: Some("w1".into()),
        });
        assert!(
            chat.has_running_tool_blocks(),
            "the promoted call animates now"
        );
        let turns = chat.turns.borrow();
        let turn = turns.last().unwrap();
        assert!(
            turn.rev > rev_before,
            "committed turn cache must rebuild for the new spinner slot"
        );
        let blocks = turn.blocks.as_deref().unwrap();
        let Block::Subagent(subagent) = blocks.last().unwrap() else {
            panic!("expected subagent block")
        };
        assert!(subagent.is_running());
    }

    #[test]
    fn batched_same_tool_finishes_land_on_their_own_blocks() {
        // A model can batch several calls of one tool in a single response:
        // rig streams every call's start before any result, so the blocks open
        // together (all running when the batch allows that concurrency). Each
        // finish must land on the block of its own call id — matching by name
        // alone reverses the outputs onto the sibling blocks (the first block
        // would show the newest list).
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "todo".into(),
            args: serde_json::json!({ "op": "add", "text": "first" }),
            parent: None,
            call_id: Some("call-1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::ToolStarted {
            name: "todo".into(),
            args: serde_json::json!({ "op": "add", "text": "second" }),
            parent: None,
            call_id: Some("call-2".into()),
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "todo".into(),
            ok: true,
            output: "Todos (0/1 done)\n  #1 [ ] first".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 1,
            call_id: Some("call-1".into()),
        });
        chat.update(ChatMessage::ToolFinished {
            name: "todo".into(),
            ok: true,
            output: "Todos (0/2 done)\n  #1 [ ] first\n  #2 [ ] second".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 1,
            call_id: Some("call-2".into()),
        });
        let text = render_turn_lines(&chat, None, 80).unwrap();
        let first_header = text.find("todo + \"first\"").expect("first header");
        let second_header = text.find("todo + \"second\"").expect("second header");
        assert!(
            first_header < second_header,
            "blocks stay in call order: {text}"
        );
        let one_done = text.find("0/1 done").expect("first list count");
        let two_done = text.find("0/2 done").expect("second list count");
        assert!(
            one_done < two_done,
            "each block shows its own call's snapshot: {text}"
        );
        assert!(
            one_done < second_header,
            "the first block's body precedes the second block: {text}"
        );
    }

    #[test]
    fn concurrent_shell_chunks_stream_into_their_own_blocks() {
        // One agent runs two `run_shell` calls in one batch: streamed output
        // chunks carry the call id the core resolved, so each lands on its
        // own block — the name match alone would route every chunk to the
        // last-created block.
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "cargo test" }),
            parent: None,
            call_id: Some("s1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "cargo clippy" }),
            parent: None,
            call_id: Some("s2".into()),
            waiting: false,
        });
        chat.update(ChatMessage::ToolOutput {
            tool: "run_shell".into(),
            parent: None,
            call_id: Some("s2".into()),
            stdout: "clippy tail".into(),
            stderr: String::new(),
        });
        chat.update(ChatMessage::ToolOutput {
            tool: "run_shell".into(),
            parent: None,
            call_id: Some("s1".into()),
            stdout: "test tail".into(),
            stderr: String::new(),
        });
        let text = render_turn_lines(&chat, None, 80).unwrap();
        let test_block = text
            .find("test tail")
            .expect("the first block got its chunk");
        let clippy_block = text
            .find("clippy tail")
            .expect("the second block got its chunk");
        let test_header = text.find("cargo test").expect("first shell header");
        let clippy_header = text.find("cargo clippy").expect("second shell header");
        assert!(
            test_header < test_block,
            "the first block streams its own output: {text}"
        );
        assert!(
            clippy_header < clippy_block && test_block < clippy_header,
            "the second block streams its own output below the first: {text}"
        );
    }

    #[test]
    fn finish_without_call_id_falls_back_to_name_and_worker() {
        // Shell-output paths (and legacy flows) have no call id; they match
        // by name + worker as before.
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({"command": "ls"}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "run_shell".into(),
            ok: true,
            output: "exit 0\nout".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 3,
            call_id: None,
        });
        let text = render_turn_lines(&chat, None, 80).unwrap();
        assert!(text.contains("out"), "finish landed on the block: {text}");
        assert!(
            text.contains("Took"),
            "finished blocks show the took meta row: {text}"
        );
    }

    #[test]
    fn commit_finishes_thinking() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::ReasoningReceived {
            content: "only thoughts".into(),
        });
        chat.update(ChatMessage::StreamDone);
        let turns = chat.turns.borrow();
        let blocks = turns.last().unwrap().blocks.as_deref().unwrap();
        assert_eq!(block_tags(blocks), vec!["R"]);
        assert!(header_text(&blocks[0]).contains("Thought"));
    }

    #[test]
    fn reload_interleaves_reasoning_between_tool_records() {
        let mut session = shuvarie_core::Session::new();
        session.push_user("do it");
        session.push_assistant("done");
        session.reasoning.insert(
            1,
            vec![
                ReasoningSegment {
                    after_tool: 0,
                    text: "start".to_string(),
                    duration_ms: 0,
                },
                ReasoningSegment {
                    after_tool: 2,
                    text: "after two tools".to_string(),
                    duration_ms: 0,
                },
                ReasoningSegment {
                    after_tool: 9,
                    text: "beyond records".to_string(),
                    duration_ms: 0,
                },
            ],
        );
        session.tool_records = vec![tool_record(1), tool_record(1)];

        let blocks = materialize_blocks(&session, 1);
        assert_eq!(block_tags(&blocks), vec!["R", "T", "T", "R", "R", "X"]);
        assert!(header_text(&blocks[0]).contains("Thought"));
    }

    #[test]
    fn reload_interleaves_text_between_tool_records() {
        let mut session = shuvarie_core::Session::new();
        session.push_user("do it");
        session.push_assistant("start\n\nmid");
        session.text_segments.insert(
            1,
            vec![
                TextSegment {
                    after_tool: 0,
                    text: "start".to_string(),
                },
                TextSegment {
                    after_tool: 2,
                    text: "\n\nmid".to_string(),
                },
            ],
        );
        session.tool_records = vec![tool_record(1), tool_record(1)];

        let blocks = materialize_blocks(&session, 1);
        assert_eq!(
            block_tags(&blocks),
            vec!["X", "T", "T", "X"],
            "text runs sit at their tool gaps; no trailing duplicate"
        );
        assert!(matches!(blocks.last().unwrap(), Block::Text(_)));
    }

    #[test]
    fn reload_keeps_trailing_text_without_segments() {
        let mut session = shuvarie_core::Session::new();
        session.push_user("do it");
        session.push_assistant("all at the end");
        session.tool_records = vec![tool_record(1)];

        let blocks = materialize_blocks(&session, 1);
        assert_eq!(block_tags(&blocks), vec!["T", "X"]);
    }

    #[test]
    fn est_walk_interleaves_text_between_tools() {
        let tools = [tool_record(1), tool_record(1)];
        let runs = [
            TextSegment {
                after_tool: 0,
                text: "before".to_string(),
            },
            TextSegment {
                after_tool: 2,
                text: "between".to_string(),
            },
            TextSegment {
                after_tool: 2,
                text: "after".to_string(),
            },
        ];
        let est = TurnEst::from_session_parts(
            Role::Assistant,
            "before\n\nbetween\n\nafter",
            &tools.iter().collect::<Vec<_>>(),
            0,
            &runs,
            false,
            false,
            None,
        );
        assert_eq!(est.tool_count, 2);
        assert_eq!(est.text_lines, 3, "one line per run");
        assert_eq!(
            est.padding_rows,
            2 * 3 * u32::from(TEXT_PADDING.1) + 2 * 2 * u32::from(BLOCK_PADDING.1),
            "padding per text run plus per tool"
        );
    }

    #[test]
    fn est_walk_without_runs_counts_one_text_block() {
        let tools = [tool_record(1)];
        let est = TurnEst::from_session_parts(
            Role::Assistant,
            "reply",
            &tools.iter().collect::<Vec<_>>(),
            0,
            &[],
            false,
            false,
            None,
        );
        assert_eq!(est.text_lines, 1);
        assert_eq!(
            est.padding_rows,
            2 * u32::from(TEXT_PADDING.1) + 2 * u32::from(BLOCK_PADDING.1)
        );
    }

    #[test]
    fn diagnostics_only_invalidate_tool_turns() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "check".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "edit_file".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "edit_file".into(),
            ok: true,
            output: String::new(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 0,
            call_id: None,
        });
        chat.update(ChatMessage::StreamDone);
        chat.update(ChatMessage::BeginUserTurn {
            content: "plain".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "reply".into(),
        });
        chat.update(ChatMessage::StreamDone);
        draw(&chat, 80, 20);

        chat.update(ChatMessage::LspDiagnostics {
            path: "src/lib.rs".into(),
            diagnostics: vec![],
        });

        let turns = chat.turns.borrow();
        let tool_turn = &turns[1];
        let text_turn = &turns[3];
        assert!(tool_turn.env_relevant);
        assert!(!text_turn.env_relevant);
        assert!(
            !tool_turn.cache.as_ref().unwrap().matches(
                79,
                tool_turn.rev,
                tool_turn.env_relevant,
                chat.env_rev
            ),
            "tool turn cache invalidated by env bump"
        );
        assert!(
            text_turn.cache.as_ref().unwrap().matches(
                79,
                text_turn.rev,
                text_turn.env_relevant,
                chat.env_rev
            ),
            "text turn cache survives env bump"
        );
    }

    #[test]
    fn in_flight_rerender_is_stable() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "make it so".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "hello".into(),
        });
        let first = render_turn_lines(&chat, None, 80).unwrap();

        chat.update(ChatMessage::TokenReceived {
            content: " world".into(),
        });
        let second = render_turn_lines(&chat, None, 80).unwrap();
        assert_ne!(first, second);

        let again = render_turn_lines(&chat, None, 80).unwrap();
        assert_eq!(second, again, "same state renders identically");
    }

    /// A session whose turns render much taller than their O(1) estimates:
    /// single-line tool outputs that wrap over many rows and long reasoning
    /// paragraphs. This is the shape that made estimate↔exact height flapping
    /// visible as scroll jitter.
    fn est_hostile_session(turns: usize) -> shuvarie_core::Session {
        let mut session = shuvarie_core::Session::new();
        for i in 0..turns {
            session.push_user(format!("do task {i}"));
            session.push_assistant(format!("done task {i}"));
            let idx = session.messages.len() as u64 - 1;
            session.reasoning.insert(
                idx,
                vec![ReasoningSegment {
                    after_tool: 0,
                    text: format!("thinking about task {i} ") + "y".repeat(600).as_str(),
                    duration_ms: 0,
                }],
            );
            session.tool_records.push(ToolRecord {
                name: "run_shell".to_string(),
                args_json: format!("{{\"command\":\"{}\"}}", "c".repeat(290)),
                output: "x".repeat(1200),
                stderr: String::new(),
                ok: true,
                killed: false,
                worker: None,
                message_id: i as u64,
                message_seq: idx,
                file_change: None,
                original_content: None,
                new_content: None,
                duration_ms: 0,
                transcript: Vec::new(),
            });
        }
        session
    }

    /// [`est_hostile_session`] with a bottom-pinned scroll position: a loaded
    /// session restores its persisted `StoredScroll`, and the fixture's
    /// default is unpinned — the viewport would open at the very top instead
    /// of following the last turn.
    fn bottom_pinned_session(turns: usize) -> shuvarie_core::Session {
        let mut session = est_hostile_session(turns);
        session.scroll.sticky = true;
        session
    }

    #[test]
    fn turn_height_stays_measured_when_cache_invalidated() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: est_hostile_session(6),
        });
        draw(&chat, 80, 20);
        let measured = chat.turns.borrow()[1].height(79, chat.env_rev);
        let est = chat.turns.borrow()[1].est.height(79);
        assert_ne!(
            measured, est,
            "session must be estimate-hostile for this test"
        );

        chat.update(ChatMessage::LspDiagnostics {
            path: "src/main.rs".into(),
            diagnostics: vec![],
        });
        assert_eq!(
            chat.turns.borrow()[1].height(79, chat.env_rev),
            measured,
            "env bump must not flip the layout height back to the estimate"
        );

        chat.turns.borrow_mut()[1].rev += 1;
        assert_eq!(
            chat.turns.borrow()[1].height(79, chat.env_rev),
            measured,
            "rev bump must not flip the layout height back to the estimate"
        );
    }

    #[test]
    fn wheel_scrolls_only_within_the_history_pane() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::TokenReceived {
            content: "hello".into(),
        });
        draw(&chat, 80, 20);
        let rect = chat.history_rect.get();
        assert!(rect.height > 0, "the history pane is laid out");

        chat.update(ChatMessage::Wheel {
            up: false,
            column: rect.x + 1,
            row: rect.y + 1,
        });
        assert_eq!(
            chat.scroll.borrow().offset,
            WHEEL_ROWS,
            "wheel-down scrolls one row per event"
        );
        chat.update(ChatMessage::Wheel {
            up: false,
            column: rect.x + 1,
            row: rect.y + 1,
        });
        assert_eq!(
            chat.scroll.borrow().offset,
            2 * WHEEL_ROWS,
            "each wheel event adds its step, so a stream of events tracks the finger"
        );
        for _ in 0..2 {
            chat.update(ChatMessage::Wheel {
                up: true,
                column: rect.x + 1,
                row: rect.y + 1,
            });
        }
        assert_eq!(chat.scroll.borrow().offset, 0);

        chat.update(ChatMessage::Wheel {
            up: true,
            column: rect.x + 1,
            row: rect.y + 1,
        });
        assert_eq!(chat.scroll.borrow().offset, 0);
        assert!(
            !chat.scroll.borrow().sticky_bottom,
            "wheel-up disengages sticky like ScrollUp"
        );

        chat.update(ChatMessage::Wheel {
            up: false,
            column: rect.x + rect.width,
            row: rect.y,
        });
        assert_eq!(
            chat.scroll.borrow().offset,
            0,
            "a wheel outside the history pane does not scroll"
        );
    }

    #[test]
    fn scroll_up_sticks_and_anchor_holds_while_streaming() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: est_hostile_session(30),
        });
        for _ in 0..3000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        for _ in 0..10 {
            chat.update(ChatMessage::ScrollUp);
        }
        draw(&chat, 80, 20);
        assert!(
            !chat.scroll.borrow().sticky_bottom,
            "scroll-up disengages sticky"
        );
        let held = chat.scroll.borrow().offset;

        for i in 0..30 {
            chat.update(ChatMessage::TokenReceived {
                content: format!("word{i} "),
            });
            chat.update(ChatMessage::SpinnerUpdate);
            if i % 3 == 0 {
                chat.update(ChatMessage::LspDiagnostics {
                    path: "src/main.rs".into(),
                    diagnostics: vec![],
                });
            }
            draw(&chat, 80, 20);
            let scroll = chat.scroll.borrow();
            assert_eq!(
                scroll.offset, held,
                "frame {i}: anchor must hold the viewport while streaming"
            );
            assert!(
                !scroll.sticky_bottom,
                "frame {i}: streaming must not re-engage sticky"
            );
        }

        for _ in 0..3000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        assert!(
            chat.scroll.borrow().sticky_bottom,
            "scrolling back to the bottom re-engages sticky"
        );
    }

    #[test]
    fn half_page_scrolling_steps_half_the_painted_viewport() {
        let mut chat = Chat::new();
        // Before the first frame the painted height is unknown, so the step
        // falls back to a single row rather than stalling on a zero-length
        // page.
        assert_eq!(chat.half_page(), 1);
        chat.update(ChatMessage::ScrollHalfPageUp);
        assert_eq!(chat.scroll.borrow().offset, 0, "no content, no movement");

        chat.update(ChatMessage::Load {
            session: bottom_pinned_session(30),
        });
        // Two frames: the first paint only measures the turns in the window,
        // so the settled bottom (what a scrolling user actually sees) is the
        // one the second paint holds.
        draw(&chat, 80, 21);
        draw(&chat, 80, 21);
        assert_eq!(chat.half_page(), 10, "half of the 21-row pane");
        let bottom = chat.scroll.borrow().offset;
        assert!(bottom > 20, "the session must overflow the viewport");

        chat.update(ChatMessage::ScrollHalfPageUp);
        draw(&chat, 80, 21);
        assert_eq!(
            chat.scroll.borrow().offset,
            bottom - 10,
            "half of the 21-row viewport, floored"
        );
        assert!(
            !chat.scroll.borrow().sticky_bottom,
            "a half-page up releases the follow pin"
        );

        chat.update(ChatMessage::ScrollHalfPageDown);
        draw(&chat, 80, 21);
        assert_eq!(chat.scroll.borrow().offset, bottom, "half a page back down");
        assert!(
            chat.scroll.borrow().sticky_bottom,
            "landing on the bottom re-engages the pin"
        );
    }

    #[test]
    fn half_page_step_follows_the_painted_height() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: bottom_pinned_session(30),
        });
        for height in [20u16, 40] {
            // Settle pinned at the bottom, then step up by half the pane.
            draw(&chat, 80, height);
            draw(&chat, 80, height);
            assert!(chat.scroll.borrow().sticky_bottom);
            let bottom = chat.scroll.borrow().offset;
            chat.update(ChatMessage::ScrollHalfPageUp);
            draw(&chat, 80, height);
            assert_eq!(
                chat.scroll.borrow().offset,
                bottom - u32::from(height) / 2,
                "a {height}-row pane steps {} rows",
                height / 2
            );
            chat.update(ChatMessage::ScrollHalfPageDown);
            draw(&chat, 80, height);
            assert_eq!(
                chat.scroll.borrow().offset,
                bottom,
                "the step back down returns to the bottom"
            );
        }
    }

    #[test]
    fn scroll_save_round_trips_through_the_persisted_anchor() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: est_hostile_session(30),
        });
        for _ in 0..3000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        for _ in 0..10 {
            chat.update(ChatMessage::ScrollUp);
        }
        draw(&chat, 80, 20);
        let saved = chat.scroll_save();
        assert!(!saved.sticky, "a released viewport saves non-sticky");
        let (turn, row) = saved.anchor.expect("a released viewport saves an anchor");
        let restored_anchor = Some((turn as usize, row as u32));

        let mut reloaded = Chat::new();
        let mut session = est_hostile_session(30);
        session.scroll = StoredScroll {
            sticky: saved.sticky,
            anchor: Some((turn, row)),
        };
        reloaded.update(ChatMessage::Load { session });
        assert!(!reloaded.scroll.borrow().sticky_bottom);
        assert!(
            reloaded.scroll.borrow().anchor.is_none(),
            "loading drops the previous session's anchor"
        );
        draw(&reloaded, 80, 20);
        assert_eq!(
            reloaded.scroll.borrow().anchor,
            restored_anchor,
            "restore lands the viewport top on the saved anchor"
        );
        draw(&reloaded, 80, 20);
        assert_eq!(
            reloaded.scroll.borrow().anchor,
            restored_anchor,
            "the restored anchor holds across frames"
        );
    }

    #[test]
    fn scroll_save_round_trips_sticky_bottom() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: est_hostile_session(30),
        });
        for _ in 0..10 {
            chat.update(ChatMessage::ScrollUp);
        }
        draw(&chat, 80, 20);
        for _ in 0..3000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        let saved = chat.scroll_save();
        assert!(saved.sticky, "the bottom-pinned viewport saves sticky");
        assert!(saved.anchor.is_none());

        let mut reloaded = Chat::new();
        let mut session = est_hostile_session(30);
        session.scroll = saved;
        reloaded.update(ChatMessage::Load { session });
        draw(&reloaded, 80, 20);
        assert!(
            reloaded.scroll.borrow().sticky_bottom,
            "restore re-pins the viewport to the bottom"
        );
    }

    #[test]
    fn fork_keeps_the_scrolled_viewport() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: est_hostile_session(60),
        });
        for _ in 0..3000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        for _ in 0..400 {
            chat.update(ChatMessage::ScrollUp);
        }
        draw(&chat, 80, 20);
        assert!(!chat.scroll.borrow().sticky_bottom);
        let held_anchor = chat.scroll.borrow().anchor;

        chat.update(ChatMessage::Forked {
            session: est_hostile_session(59),
        });
        draw(&chat, 80, 20);
        assert_eq!(
            chat.scroll.borrow().anchor,
            held_anchor,
            "undo keeps the viewport on the same content"
        );
        draw(&chat, 80, 20);
        assert_eq!(
            chat.scroll.borrow().anchor,
            held_anchor,
            "the kept anchor holds across frames"
        );
        assert!(!chat.scroll.borrow().sticky_bottom);
    }

    #[test]
    fn fork_of_the_anchored_turn_clamps_to_the_bottom() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: est_hostile_session(30),
        });
        for _ in 0..3000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        chat.update(ChatMessage::ScrollUp);
        draw(&chat, 80, 20);
        assert!(!chat.scroll.borrow().sticky_bottom);
        let (turn, _) = chat
            .scroll
            .borrow()
            .anchor
            .expect("a released viewport holds an anchor");
        assert!(
            turn >= 57,
            "one scroll-up must reach the final turns for this test"
        );

        chat.update(ChatMessage::Forked {
            session: est_hostile_session(turn / 2),
        });
        draw(&chat, 80, 20);
        assert!(
            chat.scroll.borrow().sticky_bottom,
            "an anchor in the forked-away tail lands at the bottom"
        );
    }

    #[test]
    fn fork_keeps_sticky_bottom() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: est_hostile_session(30),
        });
        for _ in 0..3000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        assert!(chat.scroll.borrow().sticky_bottom);

        chat.update(ChatMessage::Forked {
            session: est_hostile_session(29),
        });
        draw(&chat, 80, 20);
        assert!(
            chat.scroll.borrow().sticky_bottom,
            "undo at the bottom stays pinned to the shortened history"
        );
        assert!(chat.scroll.borrow().anchor.is_none());
    }

    fn session_with_user_turns(count: usize) -> shuvarie_core::Session {
        let mut session = shuvarie_core::Session::new();
        for i in 0..count {
            session.push_user(format!("prompt number {i}"));
            session.push_assistant(format!("reply number {i}"));
        }
        session
    }

    fn session_with_tool_turns(count: usize) -> shuvarie_core::Session {
        let mut session = shuvarie_core::Session::new();
        for i in 0..count {
            session.push_user(format!("do {i}"));
            session.push_assistant(format!("done {i}"));
            session.tool_records.push(ToolRecord {
                name: "read_file".to_string(),
                args_json: format!("{{\"path\":\"f{i}.rs\"}}"),
                output: (0..3)
                    .map(|l| format!("out {i}-{l}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                stderr: String::new(),
                ok: true,
                killed: false,
                worker: None,
                message_id: i as u64,
                message_seq: (2 * i + 1) as u64,
                file_change: None,
                original_content: None,
                new_content: None,
                duration_ms: 0,
                transcript: Vec::new(),
            });
        }
        session
    }

    #[test]
    fn lazy_load_materializes_window_only() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(60),
        });
        draw(&chat, 80, 20);
        {
            let turns = chat.turns.borrow();
            let materialized = turns.iter().filter(|t| t.blocks.is_some()).count();
            assert!(
                materialized > 0 && materialized < 60,
                "materialized {materialized}"
            );
            assert!(turns.last().unwrap().blocks.is_none());
            assert!(turns.first().unwrap().blocks.is_some());
        }

        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        let turns = chat.turns.borrow();
        assert!(
            turns.first().unwrap().blocks.is_none(),
            "top turns evicted after scrolling away"
        );
        assert!(turns.last().unwrap().blocks.is_some());
    }

    #[test]
    fn sticky_bottom_follows_tokens_until_scroll_up() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "hi".into(),
            attachments: Vec::new(),
        });
        for i in 0..40 {
            chat.update(ChatMessage::TokenReceived {
                content: format!("line {i}\n"),
            });
        }
        draw(&chat, 80, 10);
        assert!(chat.scroll.borrow().sticky_bottom);
        let bottom = chat.scroll.borrow().offset;
        assert!(bottom > 0, "streaming content exceeds the viewport");

        chat.update(ChatMessage::ScrollUp);
        assert!(!chat.scroll.borrow().sticky_bottom);
        chat.update(ChatMessage::TokenReceived {
            content: "more text\n".into(),
        });
        draw(&chat, 80, 10);
        assert_eq!(chat.scroll.borrow().offset, bottom - 1);
    }

    #[test]
    fn scrollbar_thumb_reaches_track_bottom_when_scrolled_to_bottom() {
        // The palette is process-wide: hold the lock so no other test's swap
        // lands between the paint and the color assertions.
        let _guard = crate::tui::theme::lock_for_tests();
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "hi".into(),
            attachments: Vec::new(),
        });
        for i in 0..40 {
            chat.update(ChatMessage::TokenReceived {
                content: format!("line {i}\n"),
            });
        }
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        assert!(
            chat.scroll.borrow().sticky_bottom,
            "streaming keeps the view pinned to the bottom"
        );
        assert_eq!(
            buf[(bar_x, 9)].symbol(),
            BAR_THUMB,
            "thumb covers the last track row"
        );
        assert_eq!(buf[(bar_x, 0)].symbol(), BAR_TRACK, "track above the thumb");
        assert_eq!(
            buf[(bar_x, 0)].fg,
            theme::text_muted(),
            "the track is dimmed"
        );
        assert_eq!(
            buf[(bar_x, 9)].fg,
            theme::accent(),
            "the thumb carries the accent"
        );
    }

    #[test]
    fn scrollbar_has_no_arrow_endcaps_and_hugs_track_top_when_fully_up() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollUp);
        }
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        assert_eq!(
            buf[(bar_x, 0)].symbol(),
            BAR_THUMB,
            "thumb hugs the top when fully scrolled up"
        );
        let bar_symbols: Vec<String> = (0..buf.area().height)
            .map(|row| buf[(bar_x, row)].symbol().to_string())
            .collect();
        assert!(
            !bar_symbols.iter().any(|s| s == "▲" || s == "▼"),
            "bar rows must not show arrow endcaps: {bar_symbols:?}"
        );
    }

    #[test]
    fn paint_shows_first_prompt_at_top_after_load() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(10),
        });
        let buf = draw(&chat, 80, 12);
        assert!(
            buf[(0, 0)].symbol() != BAR_THUMB,
            "no scrollbar at the top row of the track"
        );
        let row_text: String = (0..60).map(|x| buf[(x, 1)].symbol().to_string()).collect();
        assert!(
            row_text.contains("prompt number 0"),
            "top row shows the first prompt, got: {row_text:?}"
        );
    }

    #[test]
    fn scrollbar_fades_after_idle_and_returns_on_scroll() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        chat.scroll.borrow_mut().bar_touched = Some(Instant::now());
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        assert_eq!(buf[(bar_x, 0)].symbol(), BAR_THUMB, "bar up while live");

        // Idle past the fade window: the gutter goes bare, the reserved column
        // stays so the history does not re-wrap.
        chat.scroll.borrow_mut().bar_touched =
            Some(Instant::now() - BAR_IDLE - Duration::from_millis(1));
        let buf = draw(&chat, 80, 10);
        for row in 0..10 {
            assert_eq!(
                buf[(bar_x, row)].symbol(),
                " ",
                "row {row} bare after the idle fade"
            );
        }
        assert!(chat.scrollbar_wake().is_none(), "nothing left to wake for");

        // Any scroll brings it back, and arms the fade's wake again.
        chat.update(ChatMessage::ScrollUp);
        let buf = draw(&chat, 80, 10);
        assert!(
            (0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB),
            "scrolling wakes the bar"
        );
        assert!(
            chat.scrollbar_wake().is_some(),
            "the fade still needs its wake"
        );
    }

    #[test]
    fn scrollbar_shows_while_the_pointer_hovers_the_gutter() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        chat.scroll.borrow_mut().bar_touched =
            Some(Instant::now() - BAR_IDLE - Duration::from_millis(1));
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        assert!(!(0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB));
        assert!(chat.scrollbar_wake().is_none(), "idle bar stays hidden");

        // Moving onto the gutter reveals the bar without any scrolling, and
        // holds it there for as long as the pointer sits on it.
        chat.update(ChatMessage::Pointer {
            column: bar_x,
            row: 4,
        });
        let buf = draw(&chat, 80, 10);
        assert!(
            (0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB),
            "hovering the gutter reveals the bar"
        );
        assert!(
            (0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_TRACK),
            "the track shows alongside the thumb"
        );
        assert!(
            chat.scrollbar_wake().is_none(),
            "a hovered bar does not need a fade wake"
        );

        // Leaving the gutter hides it again: hover is the only thing keeping
        // it up, since the idle window has long passed.
        chat.update(ChatMessage::Pointer { column: 10, row: 4 });
        let buf = draw(&chat, 80, 10);
        assert!(
            !(0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB),
            "leaving the gutter fades the bar"
        );
    }

    #[test]
    fn hover_reveals_a_bar_that_answers_a_press() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollUp);
        }
        chat.scroll.borrow_mut().bar_touched =
            Some(Instant::now() - BAR_IDLE - Duration::from_millis(1));
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        assert_eq!(chat.scroll.borrow().offset, 0, "scrolled to the top");

        // The hover reveals the bar, so a press on the track below the thumb
        // pages instead of only waking it.
        chat.update(ChatMessage::Pointer {
            column: bar_x,
            row: 9,
        });
        draw(&chat, 80, 10);
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: bar_x,
            row: 9,
        });
        assert!(
            chat.scroll.borrow().offset > 0,
            "a hover-revealed bar answers the press"
        );
        assert!(
            chat.scroll.borrow().bar_hold.is_some(),
            "and the press arms its repeat"
        );
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Up,
            column: bar_x,
            row: 9,
        });
        assert!(chat.scroll.borrow().bar_hold.is_none());
    }

    #[test]
    fn hover_reveals_no_bar_when_the_content_fits() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(1),
        });
        let buf = draw(&chat, 80, 20);
        let bar_x = buf.area().width - 1;
        chat.update(ChatMessage::Pointer {
            column: bar_x,
            row: 4,
        });
        let buf = draw(&chat, 80, 20);
        for row in 0..20 {
            assert_eq!(
                buf[(bar_x, row)].symbol(),
                " ",
                "row {row}: nothing to scroll, nothing to reveal"
            );
        }
    }

    #[test]
    fn scrollbar_thumb_drag_scrolls_the_view() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollUp);
        }
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        assert_eq!(chat.scroll.borrow().offset, 0, "scrolled to the top");
        assert_eq!(buf[(bar_x, 0)].symbol(), BAR_THUMB, "thumb at the top");

        // Press the thumb, drag it to the bottom row, release.
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: bar_x,
            row: 0,
        });
        assert!(
            chat.scroll.borrow().bar_grab.is_some(),
            "a press on the thumb grabs it"
        );
        assert!(
            chat.selection.borrow().is_none(),
            "the gutter never starts a text selection"
        );
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Drag,
            column: bar_x,
            row: 9,
        });
        assert!(
            chat.scroll.borrow().offset > 0,
            "dragging the thumb down scrolls the view"
        );
        let buf = draw(&chat, 80, 10);
        assert_eq!(
            buf[(bar_x, 9)].symbol(),
            BAR_THUMB,
            "the thumb ends under the pointer at the track bottom"
        );
        assert!(
            chat.scroll.borrow().sticky_bottom,
            "dragging to the last row re-engages the bottom follow"
        );

        // A grab owns the pointer past the column's edge too.
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Drag,
            column: 10,
            row: 0,
        });
        assert_eq!(chat.scroll.borrow().offset, 0, "dragged back to the top");
        assert!(
            !chat.scroll.borrow().sticky_bottom,
            "dragging off the bottom releases the follow"
        );
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Up,
            column: bar_x,
            row: 0,
        });
        assert!(
            chat.scroll.borrow().bar_grab.is_none(),
            "release ends the drag"
        );
    }

    #[test]
    fn scrollbar_track_click_pages_toward_the_click() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        let viewport = 10u32;
        let total = chat.total_height.get();
        let max_scroll = total - viewport;
        let page = viewport - 1;

        // Park the thumb mid-track with the track showing on both sides.
        {
            let mut scroll = chat.scroll.borrow_mut();
            scroll.sticky_bottom = false;
            scroll.offset = max_scroll / 2;
        }
        let buf = draw(&chat, 80, 10);
        let (start, len) = thumb_span(viewport, viewport, total, max_scroll / 2);
        assert!(
            start > 0 && start + len < viewport,
            "thumb parked mid-track, got {start}+{len}"
        );
        assert_eq!(buf[(bar_x, start as u16)].symbol(), BAR_THUMB);

        // A click below the thumb pages down.
        let before = chat.scroll.borrow().offset;
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: bar_x,
            row: 9,
        });
        assert_eq!(
            chat.scroll.borrow().offset,
            (before + page).min(max_scroll),
            "a click below the thumb pages down"
        );

        // A click above it pages back up and releases the bottom follow.
        let buf = draw(&chat, 80, 10);
        let thumb_row = (0..10)
            .find(|row| buf[(bar_x, *row)].symbol() == BAR_THUMB)
            .expect("thumb painted");
        assert!(thumb_row > 0, "the track shows above the thumb");
        let before = chat.scroll.borrow().offset;
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: bar_x,
            row: 0,
        });
        assert_eq!(
            chat.scroll.borrow().offset,
            before.saturating_sub(page),
            "a click above the thumb pages up"
        );
        assert!(
            !chat.scroll.borrow().sticky_bottom,
            "paging up releases the follow"
        );
    }

    /// Force the held track press's repeat deadline into the past, then deliver
    /// the render loop's scrollbar wake.
    fn force_repeat(chat: &mut Chat) {
        let mut scroll = chat.scroll.borrow_mut();
        let hold = scroll.bar_hold.as_mut().expect("a held track press");
        hold.next = Instant::now() - Duration::from_millis(1);
        drop(scroll);
        chat.update(ChatMessage::ScrollbarTick);
    }

    #[test]
    fn scrollbar_track_hold_repeats_the_click_until_release() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        let viewport = 10u32;
        let total = chat.total_height.get();
        let max_scroll = total - viewport;
        let page = viewport - 1;
        {
            let mut scroll = chat.scroll.borrow_mut();
            scroll.sticky_bottom = false;
            scroll.offset = max_scroll / 2;
        }
        draw(&chat, 80, 10);

        // Press below the thumb: pages once and arms the repeat.
        let before = chat.scroll.borrow().offset;
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: bar_x,
            row: 9,
        });
        let after_press = chat.scroll.borrow().offset;
        assert_eq!(
            after_press,
            (before + page).min(max_scroll),
            "the press itself pages once"
        );
        assert_eq!(
            chat.scroll.borrow().bar_hold.expect("hold armed").dir,
            BarPage::Down
        );
        let wake = chat.scrollbar_wake().expect("repeat wake armed");
        assert!(
            wake <= BAR_REPEAT_DELAY,
            "the first repeat waits the press delay, got {wake:?}"
        );

        // A tick before the deadline leaves the view where it is.
        chat.update(ChatMessage::ScrollbarTick);
        assert_eq!(
            chat.scroll.borrow().offset,
            after_press,
            "a tick before the delay does not page"
        );
        // A drag event while holding is consumed by the bar and does not
        // disturb the repeat.
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Drag,
            column: bar_x,
            row: 5,
        });
        assert_eq!(chat.scroll.borrow().offset, after_press);
        assert!(chat.scroll.borrow().bar_hold.is_some());

        // Once the deadline passes, the wake repeats the page.
        force_repeat(&mut chat);
        assert_eq!(
            chat.scroll.borrow().offset,
            (after_press + page).min(max_scroll),
            "holding repeats the click action"
        );
        assert!(
            chat.scroll.borrow().bar_hold.is_some(),
            "the hold keeps repeating"
        );

        // Releasing stops the repeat and clears the hold.
        let held = chat.scroll.borrow().offset;
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Up,
            column: bar_x,
            row: 9,
        });
        assert!(
            chat.scroll.borrow().bar_hold.is_none(),
            "release ends the hold"
        );
        chat.update(ChatMessage::ScrollbarTick);
        assert_eq!(
            chat.scroll.borrow().offset,
            held,
            "a released press no longer repeats"
        );
    }

    #[test]
    fn scrollbar_track_hold_pages_up_and_stops_at_the_end() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        let viewport = 10u32;
        let total = chat.total_height.get();
        let max_scroll = total - viewport;
        let page = viewport - 1;
        {
            let mut scroll = chat.scroll.borrow_mut();
            scroll.sticky_bottom = false;
            scroll.offset = max_scroll / 2;
        }
        let buf = draw(&chat, 80, 10);
        let (start, _) = thumb_span(viewport, viewport, total, max_scroll / 2);
        assert!(start > 0, "track shows above the thumb");
        assert_eq!(buf[(bar_x, 0)].symbol(), BAR_TRACK);

        // Press above the thumb: pages up and holds up.
        let before = chat.scroll.borrow().offset;
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: bar_x,
            row: 0,
        });
        assert_eq!(
            chat.scroll.borrow().offset,
            before.saturating_sub(page),
            "pressing above the thumb pages up"
        );
        assert_eq!(
            chat.scroll.borrow().bar_hold.expect("hold armed").dir,
            BarPage::Up
        );
        assert!(
            !chat.scroll.borrow().sticky_bottom,
            "holding up keeps the follow released"
        );

        // Repeating walks all the way to the top and then stops on its own.
        for _ in 0..1000 {
            if chat.scroll.borrow().bar_hold.is_none() {
                break;
            }
            force_repeat(&mut chat);
        }
        assert_eq!(chat.scroll.borrow().offset, 0, "repeats to the top");
        assert!(
            chat.scroll.borrow().bar_hold.is_none(),
            "the repeat stops once the view cannot move further"
        );
        let after = chat.scroll.borrow().offset;
        chat.update(ChatMessage::ScrollbarTick);
        assert_eq!(chat.scroll.borrow().offset, after);
    }

    #[test]
    fn scrollbar_cancel_ends_a_held_track_press() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        let total = chat.total_height.get();
        let max_scroll = total - 10;
        {
            let mut scroll = chat.scroll.borrow_mut();
            scroll.sticky_bottom = false;
            scroll.offset = max_scroll / 2;
        }
        draw(&chat, 80, 10);
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: bar_x,
            row: 9,
        });
        assert!(chat.scroll.borrow().bar_hold.is_some());
        let held = chat.scroll.borrow().offset;
        chat.update(ChatMessage::ScrollbarCancel);
        assert!(
            chat.scroll.borrow().bar_hold.is_none(),
            "cancel ends the held press"
        );
        chat.update(ChatMessage::ScrollbarTick);
        assert_eq!(
            chat.scroll.borrow().offset,
            held,
            "a cancelled press never repeats"
        );
    }

    #[test]
    fn press_on_a_faded_bar_only_wakes_it() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollUp);
        }
        draw(&chat, 80, 10);
        chat.scroll.borrow_mut().bar_touched =
            Some(Instant::now() - BAR_IDLE - Duration::from_millis(1));
        let buf = draw(&chat, 80, 10);
        let bar_x = buf.area().width - 1;
        assert_eq!(buf[(bar_x, 9)].symbol(), " ", "the bar has faded");

        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: bar_x,
            row: 9,
        });
        assert_eq!(
            chat.scroll.borrow().offset,
            0,
            "a faded bar does not scroll the view under a click"
        );
        assert!(
            chat.selection.borrow().is_none(),
            "and the gutter never starts a selection either"
        );
        let buf = draw(&chat, 80, 10);
        assert!(
            (0..10).any(|row| buf[(bar_x, row)].symbol() == BAR_THUMB),
            "the press wakes the bar"
        );
    }

    #[test]
    fn thumb_span_matches_the_painted_scrollbar() {
        // The drag hit test and the widget must agree row for row, or a drag
        // lands where the thumb is not.
        for (total, viewport) in [(12u32, 2u16), (47, 5), (200, 10), (1000, 24)] {
            let viewport = u32::from(viewport);
            let max_scroll = total - viewport;
            for step in 0..=8 {
                let offset = max_scroll * step / 8;
                let area = Rect::new(0, 0, 1, viewport as u16);
                let mut buf = Buffer::empty(area);
                let mut state = bar_state(viewport, total, offset);
                chat_scrollbar().render(area, &mut buf, &mut state);
                let painted: Vec<u32> = (0..viewport)
                    .filter(|row| buf[(0, *row as u16)].symbol() == BAR_THUMB)
                    .collect();
                let (start, len) = thumb_span(viewport, viewport, total, offset);
                assert_eq!(
                    painted,
                    (start..start + len).collect::<Vec<_>>(),
                    "total={total} viewport={viewport} offset={offset}"
                );
            }
        }
    }

    #[test]
    fn thumb_geometry_is_exact_at_both_ends() {
        for (total, viewport) in [(12u32, 2u32), (47, 5), (200, 10), (1000, 24)] {
            let max_scroll = total - viewport;
            let track = viewport;
            let len = thumb_span(track, viewport, total, 0).1;
            let travel = track - len;
            assert_eq!(offset_for_thumb_start(0, track, viewport, total), 0);
            assert_eq!(
                offset_for_thumb_start(travel, track, viewport, total),
                max_scroll,
                "the thumb's last row is the last scroll offset"
            );
            let mut previous = 0;
            for start in 0..=travel {
                let offset = offset_for_thumb_start(start, track, viewport, total);
                assert!(offset >= previous, "offsets rise with the thumb");
                previous = offset;
                let (painted, painted_len) = thumb_span(track, viewport, total, offset);
                assert!(
                    painted + painted_len <= track,
                    "total={total}: thumb overruns the track"
                );
            }
        }
    }

    #[test]
    fn width_change_re_renders_window_at_new_width() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(60),
        });
        draw(&chat, 80, 20);
        assert!(chat.turns.borrow()[0].cache.as_ref().unwrap().width == 79);
        draw(&chat, 40, 20);
        let turns = chat.turns.borrow();
        assert!(
            turns[0]
                .cache
                .as_ref()
                .is_some_and(|cache| cache.width == 39),
            "window re-rendered at the new width"
        );
        assert!(
            turns.last().unwrap().cache.is_none(),
            "far turns stay unrendered after a width change"
        );
    }

    #[test]
    fn big_expanded_tool_body_paints_visible_tail_when_scrolled() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::ToolStarted {
            name: "grep".into(),
            args: serde_json::json!({ "pattern": "x" }),
            parent: None,
            call_id: None,
            waiting: false,
        });
        let output: String = (0..500)
            .map(|i| format!("out {i}: payload {i} with filler"))
            .collect::<Vec<_>>()
            .join("\n");
        chat.update(ChatMessage::ToolFinished {
            name: "grep".into(),
            ok: true,
            output,
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 0,
            call_id: None,
        });
        chat.update(ChatMessage::ToggleLastTool);
        let buf = draw(&chat, 80, 24);
        let row_text = |y: u16| {
            (0..buf.area().width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        };
        assert!(
            (0..buf.area().height).any(|y| row_text(y).contains("out 499:")),
            "tail rows of the sliced body must paint at sticky bottom"
        );
    }

    #[test]
    fn toggle_expansion_survives_eviction() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_tool_turns(30),
        });
        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        chat.update(ChatMessage::ToggleLastTool);
        let tool_idx = (0..chat.turns.borrow().len())
            .rev()
            .find(|i| {
                chat.turns.borrow()[*i]
                    .blocks
                    .as_ref()
                    .is_some_and(|blocks| blocks.iter().any(Block::is_tool))
            })
            .unwrap();
        let expanded = {
            let turns = chat.turns.borrow();
            let blocks = turns[tool_idx].blocks.as_ref().unwrap();
            let pos = blocks.iter().rposition(Block::is_tool).unwrap();
            blocks[pos].is_expanded()
        };
        assert!(expanded, "toggled tool block is expanded");

        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollUp);
        }
        draw(&chat, 80, 20);
        assert!(
            chat.turns.borrow()[tool_idx].blocks.is_none(),
            "turn evicted while scrolled away"
        );

        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        let turns = chat.turns.borrow();
        let blocks = turns[tool_idx].blocks.as_ref().unwrap();
        let pos = blocks.iter().rposition(Block::is_tool).unwrap();
        assert!(
            blocks[pos].is_expanded(),
            "expansion preserved across eviction"
        );
    }

    /// A session of `count` turns, each a `run_shell` call whose command
    /// overflows the title's collapse cap.
    fn session_with_long_shell_titles(count: usize) -> shuvarie_core::Session {
        let mut session = shuvarie_core::Session::new();
        for i in 0..count {
            session.push_user(format!("run {i}"));
            session.push_assistant(format!("ran {i}"));
            session.tool_records.push(ToolRecord {
                name: "run_shell".to_string(),
                args_json: serde_json::json!({
                    "command": (1..=14)
                        .map(|l| format!("echo {i}-{l}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .to_string(),
                output: "exit 0:\n".to_string(),
                stderr: String::new(),
                ok: true,
                killed: false,
                worker: None,
                message_id: i as u64,
                message_seq: (2 * i + 1) as u64,
                file_change: None,
                original_content: None,
                new_content: None,
                duration_ms: 0,
                transcript: Vec::new(),
            });
        }
        session
    }

    /// The last turn whose materialized tool block holds an expanded title.
    fn title_expanded_turn(chat: &Chat) -> Option<usize> {
        let turns = chat.turns.borrow();
        (0..turns.len()).rev().find(|i| {
            turns[*i].blocks.as_ref().is_some_and(|blocks| {
                blocks
                    .iter()
                    .rposition(Block::is_tool)
                    .is_some_and(|pos| blocks[pos].is_title_expanded())
            })
        })
    }

    #[test]
    fn title_expansion_survives_eviction() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_long_shell_titles(30),
        });
        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollDown);
        }
        let buf = draw(&chat, 80, 20);
        let rect = chat.history_rect.get();
        let (col, row) = row_with(&buf, "more lines").expect("a long title is on screen");
        click(&mut chat, rect.x + col, row);
        let Some(tool_idx) = title_expanded_turn(&chat) else {
            panic!("the clicked title is expanded");
        };

        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollUp);
        }
        draw(&chat, 80, 20);
        assert!(
            chat.turns.borrow()[tool_idx].blocks.is_none(),
            "turn evicted while scrolled away"
        );

        for _ in 0..6000 {
            chat.update(ChatMessage::ScrollDown);
        }
        draw(&chat, 80, 20);
        assert_eq!(
            title_expanded_turn(&chat),
            Some(tool_idx),
            "title expansion preserved across eviction"
        );
    }

    #[test]
    fn click_toggles_tool_block() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "check".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "read_file".into(),
            ok: true,
            output: String::new(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 0,
            call_id: None,
        });

        let buf = draw(&chat, 80, 20);
        let rect = chat.history_rect.get();
        let click_row = (1..buf.area().height).find(|row| buf[(0, *row)].bg == theme::success_bg());
        let Some(row) = click_row else {
            panic!("tool block background not found");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: rect.x + 5,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Up,
            column: rect.x + 5,
            row,
        });
        let expanded = chat
            .in_flight
            .borrow()
            .as_ref()
            .unwrap()
            .blocks
            .as_ref()
            .unwrap()
            .last()
            .map(Block::is_expanded);
        assert_eq!(expanded, Some(true));
    }

    #[test]
    fn focus_navigation_walks_blocks_across_turns() {
        let mut chat = Chat::new();
        assert_eq!(chat.focus_last_block(), None);
        chat.update(ChatMessage::BeginUserTurn {
            content: "first".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::BeginUserTurn {
            content: "second".into(),
            attachments: Vec::new(),
        });
        let first = BlockAddr { turn: 0, block: 0 };
        let second = BlockAddr { turn: 1, block: 0 };
        assert_eq!(chat.focus_last_block(), Some(second));
        assert_eq!(chat.focus_prev_block(second), Some(first));
        assert_eq!(chat.focus_prev_block(first), None);
        assert_eq!(chat.focus_next_block(first), Some(second));
        assert_eq!(chat.focus_next_block(second), None);
        assert!(chat.has_block(first));
        assert!(!chat.has_block(BlockAddr { turn: 2, block: 0 }));
    }

    #[test]
    fn toggle_focused_flips_the_focused_blocks_body() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "check".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "read_file".into(),
            ok: true,
            output: String::new(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 0,
            call_id: None,
        });
        let addr = BlockAddr { turn: 1, block: 0 };
        assert_eq!(in_flight_tool_state(&chat), (false, false));
        chat.toggle_focused(addr);
        assert_eq!(in_flight_tool_state(&chat), (true, false));
        chat.toggle_focused(addr);
        assert_eq!(in_flight_tool_state(&chat), (false, false));
    }

    #[test]
    fn scroll_to_block_brings_off_screen_blocks_into_view() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_user_turns(30),
        });
        let _ = draw(&chat, 80, 10);
        chat.scroll.borrow_mut().sticky_bottom = true;
        let _ = draw(&chat, 80, 10);
        let max_scroll = chat.total_height.get().saturating_sub(10);
        assert_eq!(chat.scroll.borrow().offset, max_scroll);
        let first = BlockAddr { turn: 0, block: 0 };
        chat.scroll_to_block(first);
        let _ = draw(&chat, 80, 10);
        assert_eq!(
            chat.scroll.borrow().offset,
            0,
            "focusing the top block scrolls it into view"
        );
        // A block already fully in view leaves the viewport alone.
        let second = BlockAddr { turn: 1, block: 0 };
        let before = chat.scroll.borrow().offset;
        chat.scroll_to_block(second);
        assert_eq!(chat.scroll.borrow().offset, before);
        // Focusing a block below the viewport scrolls down to it.
        let last = BlockAddr { turn: 59, block: 0 };
        chat.scroll_to_block(last);
        let _ = draw(&chat, 80, 10);
        let offset = chat.scroll.borrow().offset;
        assert!(offset > 0);
        let total = chat.total_height.get();
        let width = chat.width.get();
        let turns = chat.turns.borrow();
        let last_turn = &turns[59];
        let cache = last_turn.cache().expect("last turn rendered");
        let turn_y = total - last_turn.height(width, chat.env_rev);
        let span = cache.block_spans[0];
        assert!(offset <= turn_y + span.start);
        assert!(offset + 10 >= turn_y + span.end);
    }

    #[test]
    fn focused_block_paints_the_accent_bar_in_the_left_margin() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "hello".into(),
            attachments: Vec::new(),
        });
        let area = Rect::new(1, 0, 79, 12);
        let addr = BlockAddr { turn: 0, block: 0 };
        let buf = draw_focused_at(&chat, area, Some(addr));
        let painted: Vec<u16> = (0..12)
            .filter(|y| buf[(0, *y)].symbol() == "│" && buf[(0, *y)].fg == theme::accent())
            .collect();
        assert!(!painted.is_empty(), "focused block paints the accent bar");
        let unfocused = draw_focused_at(&chat, area, None);
        assert!((0..12).all(|y| unfocused[(0, y)].symbol() != "│"));
    }

    /// Press and release inside the history pane: the click path the mouse
    /// events take.
    fn click(chat: &mut Chat, column: u16, row: u16) {
        for kind in [super::MouseKind::Down, super::MouseKind::Up] {
            chat.update(ChatMessage::Mouse { kind, column, row });
        }
    }

    /// The live turn's last block as `(body expanded, title expanded)`.
    fn in_flight_tool_state(chat: &Chat) -> (bool, bool) {
        let in_flight = chat.in_flight.borrow();
        let block = in_flight
            .as_ref()
            .unwrap()
            .blocks
            .as_ref()
            .unwrap()
            .last()
            .unwrap();
        (block.is_expanded(), block.is_title_expanded())
    }

    /// An in-flight `run_shell` call whose command overflows the title's
    /// collapse cap: fourteen lines against a ten-line cap.
    fn long_shell_chat() -> Chat {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "run".into(),
            attachments: Vec::new(),
        });
        let command = (1..=14)
            .map(|i| format!("echo step{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": command }),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "run_shell".into(),
            ok: true,
            output: String::new(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 40,
            call_id: None,
        });
        chat
    }

    #[test]
    fn click_on_a_long_title_toggles_the_title_not_the_body() {
        let mut chat = long_shell_chat();
        let buf = draw(&chat, 80, 30);
        let rect = chat.history_rect.get();
        assert_eq!(in_flight_tool_state(&chat), (false, false));

        let (col, row) = row_with(&buf, "more lines").expect("collapse hint painted");
        click(&mut chat, rect.x + col, row);
        assert_eq!(
            in_flight_tool_state(&chat),
            (false, true),
            "the title expands on its own control"
        );

        // The whole header is the title's target: any of its rows — here the
        // title's last line, only reachable once expanded — collapses it again.
        let buf = draw(&chat, 80, 30);
        let (col, row) = row_with(&buf, "echo step14").expect("expanded title tail painted");
        click(&mut chat, rect.x + col, row);
        assert_eq!(in_flight_tool_state(&chat), (false, false));

        // Rows below the header still toggle the body.
        let buf = draw(&chat, 80, 30);
        let (col, row) = row_with(&buf, "Took ").expect("elapsed row painted");
        click(&mut chat, rect.x + col, row);
        assert_eq!(
            in_flight_tool_state(&chat),
            (true, false),
            "the body's own target is untouched"
        );
    }

    /// The buffer row holding `needle`, searched left to right.
    fn row_with(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<(u16, u16)> {
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                let line: String = (x..buf.area().width)
                    .map(|cx| buf[(cx, y)].symbol().to_string())
                    .collect::<String>();
                if let Some(col) = line.find(needle) {
                    return Some((x + col as u16, y));
                }
            }
        }
        None
    }

    #[test]
    fn drag_selects_and_copies_plain_text() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "hello brave world".into(),
            attachments: Vec::new(),
        });
        let buf = draw(&chat, 80, 20);
        let (col, row) = row_with(&buf, "hello").expect("prompt text on screen");
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: col + 1,
            row,
        });
        let (end_col, _) = row_with(&buf, "world").expect("tail on screen");
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: end_col + "world".len() as u16,
            row,
        });
        assert_eq!(chat.selected_text().as_deref(), Some("hello brave world"));
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Up,
            column: end_col + "world".len() as u16,
            row,
        });
        assert_eq!(chat.selected_text().as_deref(), Some("hello brave world"));
        assert!(chat.take_pending_copy().is_some(), "drag finalized");
        assert!(chat.take_pending_copy().is_none(), "consumed once");
    }

    #[test]
    fn small_drag_is_a_click_without_selection() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "check".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "read_file".into(),
            ok: true,
            output: String::new(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 0,
            call_id: None,
        });
        let buf = draw(&chat, 80, 20);
        let Some((col, row)) = (1..buf.area().height)
            .find_map(|row| (buf[(0, row)].bg == theme::success_bg()).then_some((5, row)))
        else {
            panic!("tool block background not found");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: col + 1,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Up,
            column: col + 1,
            row,
        });
        assert!(chat.selected_text().is_none(), "slop drag stays a click");
        let expanded = chat
            .in_flight
            .borrow()
            .as_ref()
            .unwrap()
            .blocks
            .as_ref()
            .unwrap()
            .last()
            .map(Block::is_expanded);
        assert_eq!(expanded, Some(true));
    }

    #[test]
    fn selection_cleared_on_session_load() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "hello brave world".into(),
            attachments: Vec::new(),
        });
        let buf = draw(&chat, 80, 20);
        let (col, row) = row_with(&buf, "hello").expect("prompt text");
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: col + 10,
            row,
        });
        assert!(chat.selected_text().is_some());
        chat.update(ChatMessage::Load {
            session: shuvarie_core::Session::default(),
        });
        assert!(chat.selected_text().is_none());
    }

    #[test]
    fn drag_across_wrapped_rows_copies_logical_text() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "first words here and some more words that wrap the row width\nsecond line"
                .into(),
            attachments: Vec::new(),
        });
        let buf = draw(&chat, 50, 20);
        let Some((col, row)) = row_with(&buf, "first words") else {
            panic!("first line on screen");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        let Some((end_col, end_row)) = row_with(&buf, "second line") else {
            panic!("second line on screen");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: end_col + "second line".len() as u16,
            row: end_row,
        });
        assert_eq!(
            chat.selected_text().as_deref(),
            Some("first words here and some more words that wrap the row width\nsecond line")
        );
    }

    #[test]
    fn boundary_drag_copies_visual_fragment() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "alpha beta gamma".into(),
            attachments: Vec::new(),
        });
        let buf = draw(&chat, 80, 20);
        let Some((col, row)) = row_with(&buf, "beta") else {
            panic!("text on screen");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: col + 4,
            row,
        });
        assert_eq!(chat.selected_text().as_deref(), Some("beta"));
    }

    #[test]
    fn double_click_selects_word() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "alpha beta gamma".into(),
            attachments: Vec::new(),
        });
        let buf = draw(&chat, 80, 20);
        let Some((col, row)) = row_with(&buf, "beta") else {
            panic!("text on screen");
        };
        for _ in 0..2 {
            chat.update(ChatMessage::Mouse {
                kind: super::MouseKind::Down,
                column: col,
                row,
            });
        }
        assert_eq!(chat.selected_text().as_deref(), Some("beta"));
    }

    #[test]
    fn triple_click_selects_logical_row() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "alpha beta gamma\nsecond row".into(),
            attachments: Vec::new(),
        });
        let buf = draw(&chat, 80, 20);
        let Some((col, row)) = row_with(&buf, "beta") else {
            panic!("text on screen");
        };
        for _ in 0..3 {
            chat.update(ChatMessage::Mouse {
                kind: super::MouseKind::Down,
                column: col,
                row,
            });
        }
        assert_eq!(chat.selected_text().as_deref(), Some("alpha beta gamma"));
    }

    #[test]
    fn fourth_click_starts_a_fresh_point_selection() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "alpha beta gamma".into(),
            attachments: Vec::new(),
        });
        let buf = draw(&chat, 80, 20);
        let Some((col, row)) = row_with(&buf, "beta") else {
            panic!("text on screen");
        };
        for _ in 0..4 {
            chat.update(ChatMessage::Mouse {
                kind: super::MouseKind::Down,
                column: col,
                row,
            });
        }
        assert_eq!(chat.selected_text(), None, "count wrapped to point start");
    }

    #[test]
    fn overlay_tints_boundary_row_at_screen_offset() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "alpha beta gamma".into(),
            attachments: Vec::new(),
        });
        let clip = Rect::new(10, 2, 80, 20);
        let buf = draw_at(&chat, clip);
        let Some((col, row)) = row_with(&buf, "beta") else {
            panic!("text on screen");
        };
        assert!(col >= clip.x, "text right of the clip origin");
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: col + 4,
            row,
        });
        let buf = draw_at(&chat, clip);
        let tinted: Vec<u16> = (0..buf.area().width)
            .filter(|&x| buf[(x, row)].bg == theme::selection())
            .collect();
        assert_eq!(
            tinted,
            (col..col + 4).collect::<Vec<_>>(),
            "boundary row tints exactly the selected columns on screen"
        );
    }

    #[test]
    fn overlay_tints_interior_rows_full_width_at_screen_offset() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "alpha beta gamma\nsecond row here".into(),
            attachments: Vec::new(),
        });
        let clip = Rect::new(10, 2, 80, 20);
        let buf = draw_at(&chat, clip);
        let Some((col, row)) = row_with(&buf, "beta") else {
            panic!("text on screen");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        let Some((tail_col, tail_row)) = row_with(&buf, "second") else {
            panic!("second row on screen");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: tail_col + 3,
            row: tail_row,
        });
        let buf = draw_at(&chat, clip);
        let content = clip.x..clip.x + chat_width_of(clip.width);
        for row in (row + 1)..tail_row {
            for x in 0..buf.area().width {
                assert_eq!(
                    buf[(x, row)].bg == theme::selection(),
                    content.contains(&x),
                    "interior row {row} tints exactly the content width"
                );
            }
        }
    }

    fn chat_width_of(pane_width: u16) -> u16 {
        pane_width.saturating_sub(1)
    }

    #[test]
    fn overlay_tints_only_the_selected_turn() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "first turn".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::StreamDone);
        chat.update(ChatMessage::BeginUserTurn {
            content: "second turn".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::StreamDone);
        let buf = draw(&chat, 80, 20);
        let Some((col, row)) = row_with(&buf, "second") else {
            panic!("second turn on screen");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: col + 4,
            row,
        });
        let buf = draw(&chat, 80, 20);
        let Some((_, other_row)) = row_with(&buf, "first") else {
            panic!("first turn on screen");
        };
        for x in 0..buf.area().width {
            assert_ne!(
                buf[(x, other_row)].bg,
                theme::selection(),
                "a turn outside the selection never tints"
            );
        }
    }

    #[test]
    fn overlay_tints_selection_cells() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "alpha beta gamma".into(),
            attachments: Vec::new(),
        });
        let buf = draw(&chat, 80, 20);
        let Some((col, row)) = row_with(&buf, "beta") else {
            panic!("text on screen");
        };
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Down,
            column: col,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: super::MouseKind::Drag,
            column: col + 4,
            row,
        });
        let buf = draw(&chat, 80, 20);
        let mut tinted = 0usize;
        for x in 0..buf.area().width {
            if buf[(x, row)].bg == theme::selection() {
                tinted += 1;
            }
        }
        assert_eq!(tinted, 4, "boundary row tints exactly the head cols");
    }

    #[test]
    fn bench_spinner_frame_rebuild_cost() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::TokenReceived {
            content: "Exploring the workspace now.".into(),
        });
        let big = {
            let mut s = String::new();
            for i in 0..400 {
                s.push_str(&format!("line {i}: src/module_{i}.rs:12: fn example_{i}(x: &str) -> usize {{ x.len() }}\n"));
            }
            s
        };
        for i in 0..30 {
            chat.update(ChatMessage::ToolStarted {
                name: "read_file".into(),
                args: serde_json::json!({ "path": format!("src/module_{i}.rs") }),
                parent: None,
                call_id: Some(format!("call_{i}")),
                waiting: false,
            });
            chat.update(ChatMessage::ToolFinished {
                name: "read_file".into(),
                ok: true,
                output: big.clone(),
                parent: None,
                file_change: None,
                streams: None,
                duration_ms: 12,
                call_id: Some(format!("call_{i}")),
            });
        }
        chat.update(ChatMessage::TokenReceived {
            content: "Here is what I found.".into(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "cargo test" }),
            parent: None,
            call_id: Some("call_running".into()),
            waiting: false,
        });
        let diags = BTreeMap::new();
        let env_rev = 0u64;
        let turns_len = chat.turns.borrow().len();
        {
            let mut turn = chat.in_flight.borrow_mut();
            let turn = turn.as_mut().expect("in-flight turn");
            turn.ensure_cache(
                turns_len,
                100,
                &ChatEnv {
                    lsp_diagnostics: &diags,
                    rev: env_rev,
                    media: crate::tui::session::media::shared_test_store(),
                },
                env_rev,
                TurnFlags {
                    in_flight: true,
                    interrupted_marker: false,
                },
            );
        }
        let rev_before = chat.in_flight.borrow().as_ref().expect("turn").rev;
        let started = std::time::Instant::now();
        let frames = 20;
        for _ in 0..frames {
            chat.update(ChatMessage::SpinnerUpdate);
            let mut turn = chat.in_flight.borrow_mut();
            let turn = turn.as_mut().expect("in-flight turn");
            turn.ensure_cache(
                turns_len,
                100,
                &ChatEnv {
                    lsp_diagnostics: &diags,
                    rev: env_rev,
                    media: crate::tui::session::media::shared_test_store(),
                },
                env_rev,
                TurnFlags {
                    in_flight: true,
                    interrupted_marker: false,
                },
            );
            assert!(turn.height(100, env_rev) > 0);
        }
        assert_eq!(
            chat.in_flight.borrow().as_ref().expect("turn").rev,
            rev_before,
            "spinner frames must not invalidate the turn cache"
        );
        let per_frame = started.elapsed() / frames;
        println!("spinner-frame repaint: {per_frame:?} per frame (30 blocks x 16KB output)");
        assert!(
            per_frame < std::time::Duration::from_millis(5),
            "repaint too slow: {per_frame:?}"
        );
    }

    #[test]
    fn bench_streaming_delta_cost() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "start".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "Intro paragraph before the long reply.".into(),
        });
        let diags = BTreeMap::new();
        let env_rev = 0u64;
        let turns_len = 0usize;
        let delta = "some streamed prose line that wraps a couple of times at this width\n";
        let deltas = 400;
        // Realistic streaming: paragraph breaks let the markdown cache commit
        // everything before the open paragraph, so a delta re-renders only
        // that open paragraph.
        let started = std::time::Instant::now();
        for i in 0..deltas {
            let mut content = format!("line {i}: {delta}");
            if i % 4 == 3 {
                content.push('\n');
            }
            chat.update(ChatMessage::TokenReceived { content });
            let mut turn = chat.in_flight.borrow_mut();
            let turn = turn.as_mut().expect("in-flight turn");
            turn.ensure_cache(
                turns_len,
                100,
                &ChatEnv {
                    lsp_diagnostics: &diags,
                    rev: env_rev,
                    media: crate::tui::session::media::shared_test_store(),
                },
                env_rev,
                TurnFlags {
                    in_flight: true,
                    interrupted_marker: false,
                },
            );
            assert!(turn.height(100, env_rev) > 0);
        }
        let per_delta = started.elapsed() / deltas;
        println!("streaming delta: {per_delta:?} per delta (appended + ensured cache)");
        assert!(
            per_delta < std::time::Duration::from_millis(2),
            "delta too slow: {per_delta:?}"
        );
    }

    #[test]
    fn spinner_tick_repaints_without_invalidation() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::TokenReceived {
            content: "Working on it.".into(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "ls" }),
            parent: None,
            call_id: Some("call_1".into()),
            waiting: false,
        });
        let diags = BTreeMap::new();
        let env = ChatEnv {
            lsp_diagnostics: &diags,
            rev: 0,
            media: crate::tui::session::media::shared_test_store(),
        };
        {
            let mut turn = chat.in_flight.borrow_mut();
            let turn = turn.as_mut().expect("in-flight turn");
            turn.ensure_cache(
                0,
                80,
                &env,
                0,
                TurnFlags {
                    in_flight: true,
                    interrupted_marker: false,
                },
            );
        }
        let rev_before;
        let other_lines;
        let tool_line_before;
        {
            let turn = chat.in_flight.borrow();
            let turn = turn.as_ref().expect("in-flight turn");
            let cache = turn.cache().expect("cache");
            assert!(!cache.spinners.is_empty(), "running tool must hold a slot");
            rev_before = turn.rev;
            let slot = cache.spinners[0].seg;
            tool_line_before = cache.segs[slot].segment.flattened()[0]
                .spans
                .iter()
                .map(|span| span.content.clone())
                .collect::<String>();
            other_lines = (0..cache.segs.len())
                .filter(|i| *i != slot)
                .map(|i| cache.segs[i].segment.flattened().len())
                .collect::<Vec<_>>();
        }
        chat.update(ChatMessage::SpinnerUpdate);
        let turn = chat.in_flight.borrow();
        let turn = turn.as_ref().expect("in-flight turn");
        assert_eq!(turn.rev, rev_before, "spinner tick must not bump rev");
        let cache = turn.cache().expect("cache");
        let slot = cache.spinners[0].seg;
        let tool_line = cache.segs[slot].segment.flattened()[0]
            .spans
            .iter()
            .map(|span| span.content.clone())
            .collect::<String>();
        assert_eq!(
            tool_line, tool_line_before,
            "same wall-clock frame: same glyph"
        );
        let other_lines_after: Vec<usize> = (0..cache.segs.len())
            .filter(|i| *i != slot)
            .map(|i| cache.segs[i].segment.flattened().len())
            .collect();
        assert_eq!(other_lines, other_lines_after, "non-spinner segs untouched");
        let glyph = crate::tui::spinner::spinner();
        assert!(
            tool_line.starts_with(glyph.content.as_ref()),
            "tool segment must still render the current spinner glyph: {tool_line:?}"
        );
    }

    #[test]
    fn theme_change_bumps_env_rev_and_drops_all_turn_caches() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::TokenReceived {
            content: "Working on it.".into(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "ls" }),
            parent: None,
            call_id: Some("call_1".into()),
            waiting: false,
        });
        let diags = BTreeMap::new();
        let env = ChatEnv {
            lsp_diagnostics: &diags,
            rev: 0,
            media: crate::tui::session::media::shared_test_store(),
        };
        {
            let mut turn = chat.in_flight.borrow_mut();
            let turn = turn.as_mut().expect("in-flight turn");
            turn.ensure_cache(
                0,
                80,
                &env,
                0,
                TurnFlags {
                    in_flight: true,
                    interrupted_marker: false,
                },
            );
        }
        assert!(
            chat.in_flight
                .borrow()
                .as_ref()
                .expect("in-flight")
                .cache()
                .is_some(),
            "test setup renders the turn"
        );

        chat.update(ChatMessage::ThemeChanged);
        assert_eq!(chat.env_rev, 1, "the rev re-keys block-level caches");
        assert!(
            chat.in_flight
                .borrow()
                .as_ref()
                .expect("in-flight")
                .cache()
                .is_none(),
            "the in-flight turn's cache is dropped"
        );
        assert!(
            chat.turns
                .borrow()
                .iter()
                .all(|turn| turn.cache().is_none()),
            "committed turns' caches are dropped"
        );
        assert!(
            chat.steered
                .borrow()
                .iter()
                .all(|turn| turn.cache().is_none()),
            "steered turns' caches are dropped"
        );
    }

    #[test]
    fn theme_changed_repaints_cached_markdown_lines() {
        // Serializes the process-wide palette swaps (same guard the app-level
        // picker tests use) and snapshots the stock palette to restore after.
        let guard = crate::tui::theme::lock_for_tests();
        let previous = crate::tui::theme::current();

        let mut chat = Chat::new();
        chat.update(ChatMessage::TokenReceived {
            content: "# Heading\n\nsee `inline` code".into(),
        });
        chat.update(ChatMessage::StreamDone);
        let turns = chat.turns.borrow().len();
        assert!(turns > 0, "stream done commits the turn");

        // Finds the heading and inline-code colors across the committed
        // turn's rendered cache.
        let renders = |chat: &Chat| -> (Option<Option<Color>>, Option<Option<Color>>) {
            let mut turns = chat.turns.borrow_mut();
            let idx = turns.len() - 1;
            let env_rev = 0;
            let env = ChatEnv {
                lsp_diagnostics: &BTreeMap::new(),
                rev: env_rev,
                media: crate::tui::session::media::shared_test_store(),
            };
            turns[idx].ensure_cache(
                idx,
                80,
                &env,
                env_rev,
                TurnFlags {
                    in_flight: false,
                    interrupted_marker: false,
                },
            );
            let cache = turns[idx].cache().expect("rendered cache");
            let mut heading: Option<Option<Color>> = None;
            let mut inline: Option<Option<Color>> = None;
            for line in cache.segs.iter().flat_map(|seg| seg.segment.flattened()) {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                if heading.is_none() && text.contains("Heading") {
                    heading = line
                        .spans
                        .iter()
                        .find(|s| s.content.contains("Heading"))
                        .map(|s| s.style.fg);
                }
                if inline.is_none()
                    && let Some(span) = line.spans.iter().find(|s| s.content.contains("inline"))
                {
                    inline = Some(span.style.bg);
                }
            }
            (heading, inline)
        };

        // With the stock Faerun palette: the H1 heading is bold accent gold
        // and inline code sits on the accent background.
        let (heading, inline) = renders(&chat);
        assert_eq!(heading, Some(Some(Color::Rgb(212, 175, 95))));
        assert_eq!(inline, Some(Some(Color::Rgb(52, 48, 42))));

        // A palette swap plus the cache-drop repaints both: the heading now
        // renders in Tokyo Night storm's blue accent and inline code on
        // storm's accent background.
        crate::tui::theme::set(shuvarie_core::ThemeColors::tokyo_night_storm());
        chat.update(ChatMessage::ThemeChanged);
        assert_eq!(chat.env_rev, 1, "the swap re-keys block-level caches");
        let (heading, inline) = renders(&chat);
        assert_eq!(heading, Some(Some(Color::Rgb(122, 162, 247))));
        assert_eq!(inline, Some(Some(Color::Rgb(50, 60, 89))));

        crate::tui::theme::set(previous);
        drop(guard);
    }

    fn steered_contents(chat: &Chat) -> Vec<String> {
        chat.steered
            .borrow()
            .iter()
            .map(|turn| {
                let blocks = turn.blocks.as_deref().unwrap();
                let Block::Steered(block) = &blocks[0] else {
                    panic!("not a steered block");
                };
                block
                    .view(80)
                    .into_iter()
                    .flat_map(|segment| segment.flattened())
                    .skip(1)
                    .map(|line| {
                        line.spans
                            .iter()
                            .map(|span| span.content.clone())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    }

    #[test]
    fn steered_queue_lifecycle() {
        let mut chat = Chat::new();
        assert!(!chat.has_steered());

        chat.update(ChatMessage::SteeredQueued {
            content: "first".into(),
        });
        chat.update(ChatMessage::SteeredQueued {
            content: "second".into(),
        });
        assert_eq!(
            steered_contents(&chat),
            vec!["first".to_string(), "second".into()]
        );

        chat.update(ChatMessage::SteeredDispatched);
        assert_eq!(steered_contents(&chat), vec!["second".to_string()]);

        chat.update(ChatMessage::SteeredRecalled);
        assert!(!chat.has_steered());

        chat.update(ChatMessage::SteeredQueued {
            content: "x".into(),
        });
        chat.update(ChatMessage::SteeredCleared);
        assert!(!chat.has_steered());
    }

    #[test]
    fn steered_entries_render_below_in_flight_turn() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "first prompt".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "streaming answer".into(),
        });
        chat.update(ChatMessage::SteeredQueued {
            content: "queued prompt".into(),
        });
        let buf = draw(&chat, 100, 24);
        let row_text = |y: u16| {
            (0..buf.area().width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        };
        let find = |needle: &str| {
            (0..buf.area().height)
                .map(|y| (y, row_text(y)))
                .find(|(_, text)| text.contains(needle))
                .map(|(y, _)| y)
        };
        let (header, body, stream) = (
            find("steered").expect("steered header should render"),
            find("queued prompt").expect("steered body should render"),
            find("streaming answer").expect("in-flight turn should render"),
        );
        assert!(row_text(header).contains("sends after the current action"));
        assert!(
            body > stream,
            "steered entry renders below the in-flight turn"
        );
    }

    #[test]
    fn interrupted_turn_kills_running_tool_blocks() {
        // The interrupt lands mid-tool: the block must reach a terminal state
        // (killed, keeping its streamed output) instead of vanishing, and the
        // committed turn must stop animating.
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({"command": "sleep 30"}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolOutput {
            tool: "run_shell".into(),
            parent: None,
            call_id: None,
            stdout: "partial output".into(),
            stderr: String::new(),
        });
        chat.update(ChatMessage::StreamCancelled);

        assert!(chat.in_flight.borrow().is_none());
        assert!(chat.interrupted, "turn committed as interrupted");
        assert!(!chat.has_running_tool_blocks(), "no block animates anymore");
        let turns = chat.turns.borrow();
        let turn = turns.last().unwrap();
        let blocks = turn.blocks.as_deref().unwrap();
        let Block::Tool(tool) = &blocks[0] else {
            panic!("expected the killed tool block");
        };
        assert!(!tool.is_running());
        drop(turns);

        let text = render_turn_lines(&chat, Some(1), 80).unwrap();
        assert!(text.contains("⏹"), "killed marker in the header: {text}");
        assert!(text.contains("killed"), "killed label: {text}");
        assert!(text.contains("partial"), "streamed output kept: {text}");
        assert!(
            text.contains("Took"),
            "killed block shows its duration: {text}"
        );
        assert!(!text.contains("Elapsed "), "the run is over: {text}");
    }

    #[test]
    fn interrupted_text_turn_keeps_thinking_and_text() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ReasoningReceived {
            content: "thinking".into(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "partial reply".into(),
        });
        chat.update(ChatMessage::StreamError {
            error: "boom".into(),
        });
        let text = render_turn_lines(&chat, Some(1), 80).unwrap();
        assert!(text.contains("Thought"), "thinking finalized: {text}");
        assert!(text.contains("partial reply"));
        assert!(!text.contains("Thinking..."), "no frozen thinking header");
        assert!(chat.interrupted);
    }

    #[test]
    fn retry_cut_drops_running_tools_and_keeps_the_resumed_reply() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "partial reply".into(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: Some("c1".into()),
            waiting: false,
        });
        // A retryable failure cuts the attempt: the running call belonged to
        // it and the retry re-issues whatever it still needs.
        chat.update(ChatMessage::AttemptCut);
        chat.update(ChatMessage::TokenReceived {
            content: "\n\nresumed".into(),
        });
        chat.update(ChatMessage::StreamDone);

        assert!(
            !chat.interrupted,
            "the retry commits a normal turn, not an interrupted one"
        );
        assert!(
            !chat.has_running_tool_blocks(),
            "the cut attempt's call is not left spinning"
        );
        let turns = chat.turns.borrow();
        let blocks = turns.last().unwrap().blocks.as_deref().unwrap();
        assert!(
            blocks.iter().all(|block| !matches!(block, Block::Tool(_))),
            "the cut call's block is gone from the reply"
        );
        drop(turns);
        let text = render_turn_lines(&chat, Some(1), 80).unwrap();
        assert!(text.contains("partial reply"), "{text}");
        assert!(text.contains("resumed"), "{text}");
        assert!(!text.contains("read_file"), "no dead tool block: {text}");
    }

    #[test]
    fn timeout_killed_shell_finishes_as_killed() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({"command": "cargo build", "timeout_secs": 30}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "run_shell".into(),
            ok: false,
            output: "timeout 30s:\nsome partial output".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 30_100,
            call_id: None,
        });
        let text = render_turn_lines(&chat, None, 80).unwrap();
        assert!(
            text.contains("⏹"),
            "timeout kill shows the stop marker: {text}"
        );
        assert!(
            !text.contains("✗"),
            "a timeout kill is not a failure: {text}"
        );
        assert!(
            text.contains("timeout 30s"),
            "the timeout label stays: {text}"
        );
    }

    #[test]
    fn shell_exit_failure_stays_failed() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "run_shell".into(),
            args: serde_json::json!({"command": "false"}),
            parent: None,
            call_id: None,
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "run_shell".into(),
            ok: false,
            output: "exit 1:\nboom".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 12,
            call_id: None,
        });
        let text = render_turn_lines(&chat, None, 80).unwrap();
        assert!(
            text.contains("✗"),
            "real failure keeps the error marker: {text}"
        );
        assert!(!text.contains("⏹"), "no stop marker on a failure: {text}");
    }

    /// Cells painted with the search-match background, as `(x, y)` screen
    /// positions.
    fn search_tinted(buf: &ratatui::buffer::Buffer) -> Vec<(u16, u16)> {
        let bg = theme::search_match();
        let mut hits = Vec::new();
        for y in 0..buf.area().height {
            for x in 0..buf.area().width {
                if buf[(x, y)].bg == bg {
                    hits.push((x, y));
                }
            }
        }
        hits
    }

    #[test]
    fn search_tints_needle_cells_in_painted_rows() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut session = shuvarie_core::Session::new();
        session.push_user("alpha needle gamma");
        session.push_assistant("delta epsilon");
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load { session });

        chat.set_search(Some("needle".into()));
        let buf = draw(&chat, 80, 24);
        let hits = search_tinted(&buf);
        assert_eq!(
            hits.len(),
            "needle".chars().count(),
            "exactly the needle's cells are tinted: {hits:?}"
        );
        let row = hits.first().map_or(String::new(), |&(_, y)| {
            (0..buf.area().width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect()
        });
        assert!(row.contains("needle"), "tinted row shows the needle");
        assert_eq!(
            chat.search_matches.get(),
            1,
            "the tooltip gets the on-screen match count"
        );

        chat.set_search(Some("delta".into()));
        let buf = draw(&chat, 80, 24);
        assert!(
            !search_tinted(&buf).is_empty(),
            "a new needle re-tints its own rows"
        );

        chat.set_search(None);
        let buf = draw(&chat, 80, 24);
        assert!(search_tinted(&buf).is_empty(), "closing clears the tint");
    }

    #[test]
    fn search_tint_counts_only_visible_rows() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut session = shuvarie_core::Session::new();
        for i in 0..40 {
            session.push_user(format!("needle turn {i}"));
            session.push_assistant("filler");
        }
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load { session });
        chat.set_search(Some("needle".into()));
        draw(&chat, 80, 12);
        let visible = chat.search_matches.get();
        assert!(
            visible < 40,
            "only the viewport's matches are counted: {visible}"
        );
        assert!(visible > 0, "the sticky-bottom viewport shows matches");
    }

    /// The dimmed footer the core reports for a finished turn.
    const FOOTER: &str = "Took 12.4s · anthropic/claude-sonnet-4-5 (plan)";

    fn footer_meta(ms: u64) -> shuvarie_core::MessageMeta {
        shuvarie_core::MessageMeta {
            model_code: Some("anthropic/claude-sonnet-4-5".into()),
            scene: Some("plan".into()),
            duration_ms: Some(ms),
        }
    }

    /// A session whose single reply carries a footer.
    fn session_with_footer() -> shuvarie_core::Session {
        let mut session = shuvarie_core::Session::new();
        session.push_user("go");
        session.push_assistant("done");
        session.message_meta.insert(1, footer_meta(12_400));
        session
    }

    #[test]
    fn live_reply_renders_its_footer() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "done".into(),
        });
        // The core reports the turn's metadata just before its terminal event.
        chat.update(ChatMessage::TurnMeta {
            meta: footer_meta(12_400),
        });
        chat.update(ChatMessage::StreamDone);
        let reply = render_turn_lines(&chat, Some(1), 80).unwrap();
        assert!(reply.contains(FOOTER), "{reply}");
        assert!(
            reply.trim_end().ends_with(FOOTER),
            "the footer closes the turn: {reply}"
        );
        let prompt = render_turn_lines(&chat, Some(0), 80).unwrap();
        assert!(
            !prompt.contains("Took"),
            "user turns carry no footer: {prompt}"
        );
    }

    #[test]
    fn footer_renders_only_under_the_turn_that_reported_it() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "first".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "one".into(),
        });
        chat.update(ChatMessage::StreamDone);
        chat.update(ChatMessage::BeginUserTurn {
            content: "second".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "two".into(),
        });
        chat.update(ChatMessage::TurnMeta {
            meta: footer_meta(12_400),
        });
        chat.update(ChatMessage::StreamDone);

        assert!(
            !render_turn_lines(&chat, Some(1), 80)
                .unwrap()
                .contains("Took"),
            "the first reply reports nothing"
        );
        assert!(
            render_turn_lines(&chat, Some(3), 80)
                .unwrap()
                .contains(FOOTER),
            "the second reply wears the footer"
        );
    }

    #[test]
    fn reloaded_session_renders_the_stored_footer() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_footer(),
        });
        // The lazy slot's metadata must survive materialization.
        draw(&chat, 80, 20);
        let reply = render_turn_lines(&chat, Some(1), 79).unwrap();
        assert!(reply.contains(FOOTER), "{reply}");
        assert!(
            !render_turn_lines(&chat, Some(0), 79)
                .unwrap()
                .contains("Took"),
            "the prompt's stored row has no footer"
        );
    }

    #[test]
    fn interrupted_turn_keeps_its_footer() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::TokenReceived {
            content: "half".into(),
        });
        chat.update(ChatMessage::TurnMeta {
            meta: footer_meta(12_400),
        });
        chat.update(ChatMessage::StreamCancelled);
        assert!(chat.interrupted, "the cut marks the turn");
        let reply = render_turn_lines(&chat, Some(1), 80).unwrap();
        assert!(reply.contains(FOOTER), "{reply}");

        // `render_turn_lines` never draws the marker; render the turn's cache
        // with it to pin the footer below it.
        let diags = BTreeMap::new();
        let env = ChatEnv {
            lsp_diagnostics: &diags,
            rev: 0,
            media: &chat.media,
        };
        let turns = chat.turns.borrow();
        let cache = render_turn_cache(
            &turns[1],
            1,
            TurnFlags {
                in_flight: false,
                interrupted_marker: true,
            },
            80,
            &env,
            chat.env_rev,
        )
        .unwrap();
        let rows: Vec<String> = cache
            .segs
            .iter()
            .flat_map(|seg| seg.segment.flattened())
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect();
        let marker = rows
            .iter()
            .position(|row| row.contains("(interrupted)"))
            .expect("the marker renders");
        let footer = rows
            .iter()
            .position(|row| row.contains("Took"))
            .expect("the footer renders");
        assert!(marker < footer, "marker over timing: {rows:?}");
    }

    #[test]
    fn footerless_turn_reports_nothing() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::TokenReceived {
            content: "done".into(),
        });
        // An all-unknown report (a model outside the catalog, a turn whose
        // clock never started) renders nothing rather than a blank line.
        chat.update(ChatMessage::TurnMeta {
            meta: shuvarie_core::MessageMeta::default(),
        });
        chat.update(ChatMessage::StreamDone);
        let reply = render_turn_lines(&chat, Some(0), 80).unwrap();
        assert!(!reply.contains("Took"), "{reply}");
        assert!(
            chat.turns.borrow()[0].meta.is_some(),
            "reported, just empty"
        );
        assert_eq!(chat.turns.borrow()[0].est.meta_rows, 0);
    }

    #[test]
    fn footer_estimate_matches_the_measured_height() {
        for width in [80u16, 60, 40] {
            let mut chat = Chat::new();
            chat.update(ChatMessage::Load {
                session: session_with_footer(),
            });
            draw(&chat, width, 40);
            let measured = chat.turns.borrow()[1].height(width - 1, chat.env_rev);
            let est = chat.turns.borrow()[1].est.height(width - 1);
            assert_eq!(
                est, measured,
                "width {width}: the footer's rows must be in the estimate too"
            );
        }
    }

    #[test]
    fn footer_wrap_stays_inside_the_turn() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session_with_footer(),
        });
        // 24 content columns cannot hold `anthropic/claude-sonnet-4-5` (27
        // columns) on one row, so the footer wraps over several.
        draw(&chat, 25, 40);
        let measured = chat.turns.borrow()[1].height(24, chat.env_rev);
        let est = chat.turns.borrow()[1].est.height(24);
        // The estimate wraps greedily, so a word wider than the viewport can
        // cost the rendered line one row more; it never costs fewer.
        assert!(
            measured == est || measured == est + 1,
            "measured {measured} vs estimate {est} at width 24"
        );
        assert!(measured > chat.turns.borrow()[0].height(24, chat.env_rev));
    }
    /// A subagent spawn is one block in the main chat: its inner tool calls,
    /// text and reasoning land inside the block (for the drawer), never as
    /// main-chat blocks.
    #[test]
    fn subagent_inner_activity_stays_inside_its_block() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::SubagentStarted {
            instruction: "look around".into(),
            call_id: Some("call-1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::SubagentReasoning {
            parent: "call-1".into(),
            text: "thinking".into(),
        });
        chat.update(ChatMessage::SubagentText {
            parent: "call-1".into(),
            text: "looking".into(),
        });
        chat.update(ChatMessage::ToolStarted {
            name: "grep".into(),
            args: serde_json::json!({ "pattern": "x" }),
            parent: Some("call-1".into()),
            call_id: Some("t1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::ToolFinished {
            name: "grep".into(),
            ok: true,
            output: "hit".into(),
            parent: Some("call-1".into()),
            file_change: None,
            streams: None,
            duration_ms: 3,
            call_id: Some("t1".into()),
        });
        chat.update(ChatMessage::SubagentFinished {
            ok: true,
            duration_ms: 40,
            call_id: Some("call-1".into()),
        });
        let text = render_turn_lines(&chat, None, 80).unwrap();
        assert_eq!(
            text.matches("subagent").count(),
            1,
            "exactly one subagent row in the main chat: {text}"
        );
        assert!(
            !text.contains("grep"),
            "the inner tool call is not a main-chat block: {text}"
        );
        let in_flight = chat.in_flight.borrow();
        let blocks = in_flight.as_ref().unwrap().blocks.as_deref().unwrap();
        assert_eq!(blocks.len(), 1, "one block for the whole spawn");
        let Block::Subagent(subagent) = &blocks[0] else {
            panic!("expected a subagent block");
        };
        assert_eq!(subagent.status(), SubagentStatus::Ok);
        assert_eq!(
            subagent.inner_len(),
            3,
            "reasoning + text + the inner tool call"
        );
    }

    /// Expanding a subagent block (Enter on a focused block, a click, or
    /// Ctrl+O) opens the drawer; the same toggle closes it, and Esc closes it.
    #[test]
    fn expanding_a_subagent_opens_the_drawer_and_esc_closes_it() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::SubagentStarted {
            instruction: "look around".into(),
            call_id: Some("call-1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::SubagentText {
            parent: "call-1".into(),
            text: "found it".into(),
        });
        assert!(!chat.is_drawer_open());
        let addr = BlockAddr { turn: 1, block: 0 };
        // Focus-Enter goes through toggle_focused.
        chat.toggle_focused(addr);
        assert!(
            chat.is_drawer_open(),
            "Enter on a focused subagent opens it"
        );
        chat.update(ChatMessage::Drawer(DrawerMove::Close));
        assert!(!chat.is_drawer_open(), "Esc closes the drawer");

        // The same toggle closes it again.
        chat.toggle_focused(addr);
        assert!(chat.is_drawer_open());
        chat.toggle_focused(addr);
        assert!(!chat.is_drawer_open(), "a second toggle closes it");

        // Ctrl+O on a non-subagent block opens the newest subagent's drawer.
        chat.update(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({ "path": "x" }),
            parent: None,
            call_id: Some("r1".into()),
            waiting: false,
        });
        let tool_addr = BlockAddr { turn: 1, block: 1 };
        chat.update(ChatMessage::OpenSubagent { addr: tool_addr });
        assert!(
            chat.is_drawer_open(),
            "Ctrl+O falls back to the newest subagent"
        );
    }

    /// A reloaded session rebuilds the subagent as one block with its inner
    /// chat available to the drawer, and no inline inner tools.
    #[test]
    fn reloaded_subagent_record_is_one_block_with_its_transcript() {
        let mut session = shuvarie_core::Session::new();
        session.push_user("go");
        session.push_assistant("done");
        session.tool_records.push(ToolRecord {
            name: shuvarie_llm::SUBAGENT_TOOL_NAME.into(),
            args_json: serde_json::json!({ "instruction": "look around" }).to_string(),
            output: "summary".into(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 2,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 1_500,
            transcript: vec![
                shuvarie_core::tool_record::SubagentItem::Text {
                    text: "looking".into(),
                },
                shuvarie_core::tool_record::SubagentItem::Tool {
                    name: "grep".into(),
                    args_json: r#"{"pattern":"x"}"#.into(),
                    output: "hit".into(),
                    stderr: String::new(),
                    ok: true,
                    killed: false,
                    duration_ms: 4,
                    file_change: None,
                },
            ],
        });
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load { session });
        // Render the chat once so the lazy turn materializes its blocks.
        draw(&chat, 80, 20);
        let text = render_turn_lines(&chat, Some(1), 80).unwrap();
        assert!(text.contains("subagent"), "{text}");
        let turns = chat.turns.borrow();
        let blocks = turns[1].blocks.as_deref().unwrap();
        assert!(
            blocks.iter().all(|block| !matches!(block, Block::Tool(_))),
            "no inline tool blocks on reload"
        );
        let subagent = blocks
            .iter()
            .find_map(Block::as_subagent)
            .expect("a subagent block");
        assert_eq!(subagent.status(), SubagentStatus::Ok);
        assert_eq!(subagent.inner_len(), 2);
    }

    /// Clicking a subagent block's header row opens the drawer holding the
    /// subagent's own chat — the same target Enter on a focused block and
    /// Ctrl+O hit — and leaves the block focused.
    #[test]
    fn click_on_a_subagent_block_opens_the_drawer() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "go".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::SubagentStarted {
            instruction: "look around".into(),
            call_id: Some("call-1".into()),
            waiting: false,
        });
        chat.update(ChatMessage::SubagentText {
            parent: "call-1".into(),
            text: "found it".into(),
        });
        let addr = BlockAddr { turn: 1, block: 0 };
        assert!(!chat.is_drawer_open());

        let buf = draw(&chat, 80, 20);
        let rect = chat.history_rect.get();
        let (col, row) = row_with(&buf, "subagent").expect("subagent header painted");
        click(&mut chat, rect.x + col, row);
        assert!(chat.is_drawer_open(), "the click opens the drawer");
        assert_eq!(
            chat.take_pending_focus(),
            Some(addr),
            "the block takes focus"
        );
    }
}

#[cfg(test)]
mod media_hits_tests {
    use super::tests::draw;
    use super::*;
    use crate::tui::session::segment::{HitKind, HitRegion};
    use crate::tui::session::virtualizer::render_turn_cache;

    /// The image slot a hit region addresses, if it is a media hit.
    fn media_slot(hit: &HitRegion) -> Option<u16> {
        match hit.kind {
            HitKind::Media(slot) => Some(slot),
            HitKind::Body | HitKind::Title | HitKind::Code => None,
        }
    }
    fn image_attachment(sha: &str) -> shuvarie_llm::Attachment {
        shuvarie_llm::Attachment {
            kind: shuvarie_llm::AttachmentKind::Image,
            name: "shot.png".into(),
            media_type: "image/png".into(),
            size: 2048,
            sha256: sha.into(),
        }
    }

    /// A session with one user turn carrying one image, applied as the
    /// chat's stored state (the committed-turn path of the inventory).
    fn stored_chat_with_image() -> (Chat, shuvarie_core::Session) {
        let mut session = shuvarie_core::Session::new();
        session.push_user_with("look", vec![image_attachment("sha_media")]);
        let mut chat = Chat::new();
        chat.update(ChatMessage::Load {
            session: session.clone(),
        });
        (chat, session)
    }

    /// The turn's hit regions at the given width (mirrors the live env).
    fn turn_hits(chat: &Chat, idx: Option<usize>, width: u16) -> Vec<HitRegion> {
        let diags = BTreeMap::new();
        let env = ChatEnv {
            lsp_diagnostics: &diags,
            rev: 0,
            media: &chat.media,
        };
        let turns = chat.turns.borrow();
        let flight = chat.in_flight.borrow();
        let (turn, turn_idx) = match idx {
            Some(i) => (&turns[i], i),
            None => (
                flight.as_ref().expect("in-flight turn present"),
                turns.len(),
            ),
        };
        render_turn_cache(
            turn,
            turn_idx,
            TurnFlags {
                in_flight: false,
                interrupted_marker: false,
            },
            width,
            &env,
            0,
        )
        .unwrap()
        .hits
    }

    #[test]
    fn committed_image_inventory_orders_and_addresses() {
        let (mut chat, _) = stored_chat_with_image();
        assert!(chat.has_images());
        assert_eq!(
            chat.image_inventory(),
            vec![("sha_media".to_string(), "shot.png".to_string())]
        );
        // A committed turn is lazy until materialized; the viewport does it
        // when visible — the click path works on visible turns. But the
        // inventory addresses the stored session directly.
        chat.ensure_materialized(0);
        // Unloaded media renders the chip only: no image rows, no hits.
        assert!(
            turn_hits(&chat, Some(0), 60)
                .iter()
                .all(|hit| media_slot(hit).is_none())
        );
        // Loaded, the image rows stamp their hit region. A between-frames
        // pass fills the render entry after the arrival.
        chat.update(ChatMessage::MediaArrived {
            items: vec![(
                "sha_media".into(),
                Some(MediaBytes(media_png(48, 24).into())),
            )],
        });
        chat.width.set(60);
        chat.ensure_media_renders();
        let hits = turn_hits(&chat, Some(0), 60);
        let media_hit = hits
            .iter()
            .find(|hit| media_slot(hit).is_some())
            .expect("the media segment stamps an image hit");
        assert_eq!(media_slot(media_hit), Some(0));
        // The hit's rows sit below the turn's header row(s): non-trivial.
        assert!(media_hit.end > media_hit.start);
        assert!(media_hit.start >= 1, "below the prompt text");
    }

    #[test]
    fn click_on_an_image_region_opens_the_viewer_at_it() {
        let (mut chat, _) = stored_chat_with_image();
        // Materialize, then paint once cold (chip) — that first paint stores
        // chat.width for the executor pass, exactly as the real loop runs.
        chat.ensure_materialized(0);
        draw(&chat, 61, 20);
        chat.update(ChatMessage::MediaArrived {
            items: vec![(
                "sha_media".into(),
                Some(MediaBytes(media_png(48, 24).into())),
            )],
        });
        // The arrival bumped the materialized turn; the executor pass fills
        // the render entry, and the next paint rebuilds the cache warm.
        chat.ensure_media_renders();
        draw(&chat, 61, 20);
        let hits = turn_hits(&chat, Some(0), 60);
        let media_hit = hits
            .iter()
            .find(|hit| media_slot(hit).is_some())
            .expect("image hit stamped");
        // The mouse click maps through the painted frame's hit rows using
        // the pane rect the paint stored.
        let rect = chat.history_rect.get();
        let row = rect.y + u16::try_from(media_hit.start).unwrap();
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Down,
            column: rect.x + 2,
            row,
        });
        chat.update(ChatMessage::Mouse {
            kind: MouseKind::Up,
            column: rect.x + 2,
            row,
        });
        assert_eq!(
            chat.take_media_open(),
            Some((0, media_slot(media_hit).unwrap())),
            "the image click opens the viewer"
        );
        assert_eq!(chat.take_media_open(), None, "draining empties the request");
    }

    #[test]
    fn live_turns_extend_the_inventory() {
        let (mut chat, _) = stored_chat_with_image();
        chat.update(ChatMessage::BeginUserTurn {
            content: "again".into(),
            attachments: vec![image_attachment("sha_live")],
        });
        chat.update(ChatMessage::MediaArrived {
            items: vec![(
                "sha_live".into(),
                Some(MediaBytes(media_png(48, 24).into())),
            )],
        });
        let inventory = chat.image_inventory();
        assert_eq!(
            inventory,
            vec![
                ("sha_media".to_string(), "shot.png".to_string()),
                ("sha_live".to_string(), "shot.png".to_string()),
            ]
        );
        // The live turn sits at stored_len; clicking its image maps through.
        // A between-frames pass fills its entry at the helpers' width first.
        chat.width.set(60);
        chat.ensure_media_renders();
        let hits = turn_hits(&chat, Some(1), 60);
        let media_hit = hits
            .iter()
            .find(|hit| media_slot(hit).is_some())
            .expect("live turn stamps an image hit");
        let (pos, item) = chat
            .image_hit_item(1, media_slot(media_hit).unwrap())
            .expect("the live click maps into the gallery");
        assert_eq!(pos, 1);
        assert_eq!(item.0, "sha_live");
    }

    fn media_png(width: u32, height: u32) -> Vec<u8> {
        use image::ImageEncoder;
        use image::codecs::png::PngEncoder;
        let img = image::ImageBuffer::from_fn(width, height, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 90])
        });
        let mut out = Vec::new();
        PngEncoder::new(std::io::Cursor::new(&mut out))
            .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    /// A user-pasted markdown table wider than the prompt block's inset text
    /// width: every row — the bottom border last — must reach the frame. The
    /// cached markdown's wrapped-row counts have to be built at the text width
    /// the segment paints at, not at the outer content width, or the block
    /// reserves too few rows and the table's tail is cut off (the text after it
    /// landing where the table's body belongs).
    #[test]
    fn prompt_table_paints_every_row_inside_its_block() {
        let mut chat = Chat::new();
        chat.update(ChatMessage::BeginUserTurn {
            content: "| aaaaaa | bbbbbb | cccccc | dddddd |\n|---|---|---|---|\n| 1 | 2 | 3 | 4 |\n\nafter text".into(),
            attachments: Vec::new(),
        });
        chat.update(ChatMessage::StreamDone);

        // Width 39: 38 content columns, a 34-column inset text width, and a
        // 37-column table row that wraps inside the block.
        let buf = draw(&chat, 39, 20);
        let rows: Vec<String> = (0..20)
            .map(|y| {
                (0..39)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        let all = rows.join("\n");
        assert!(all.contains("│ 1      │"), "the last table row: {all}");
        assert!(all.contains("└"), "the bottom border: {all}");
        assert!(
            rows.iter().position(|row| row.contains("after text"))
                > rows.iter().position(|row| row.contains("└")),
            "the following text stays below the table: {all}"
        );
    }
}
