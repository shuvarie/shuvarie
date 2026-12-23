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
pub(crate) mod tests;

#[cfg(test)]
mod media_hits_tests;
