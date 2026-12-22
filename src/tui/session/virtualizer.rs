use std::collections::BTreeSet;

use ratatui::prelude::*;
use shuvarie_core::tool_record::ToolRecord;
use shuvarie_core::tools::todos::parse_items;
use shuvarie_core::{MessageMeta, Role};
use shuvarie_db::TextSegment;
use shuvarie_llm::{FileChange, PatchFileKind};
use unicode_width::UnicodeWidthStr;

use super::blocks::{
    Block, BlockMessage, ChatEnv, ReasoningBlock, ReasoningMessage, TextBlock, TextMessage,
    ToolMessage, format_duration_ms, hides_output_when_collapsed, shows_elapsed, title_rows_json,
};
use super::segment::{BLOCK_PADDING, BlockAddr, HitKind, HitRegion, Segment, TEXT_PADDING};
use crate::tui::theme;

/// Estimated row counters of one turn. Collected once (from stored session
/// data at load, or from block state at materialization/mutation) so heights
/// re-estimate in O(1) per width change without touching markdown rendering.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TurnEst {
    pub text_lines: u32,
    pub text_width: u32,
    pub tool_count: u32,
    pub tool_rows: u32,
    pub tool_header_width: u32,
    pub reasoning_rows: u32,
    pub deco_rows: u32,
    pub padding_rows: u32,
    /// The turn's metadata footer: its source rows (1 or 0) and rendered
    /// width, folded in the way body text is so a narrow viewport's wrap is
    /// predicted instead of guessed. `0`/`0` when the turn has no footer. The
    /// prediction wraps greedily, like the body-text counters: a word wider
    /// than the viewport can cost the rendered footer one row more.
    pub meta_rows: u32,
    pub meta_width: u32,
}

impl TurnEst {
    pub fn add(&mut self, other: &Self) {
        self.text_lines += other.text_lines;
        self.text_width += other.text_width;
        self.tool_count += other.tool_count;
        self.tool_rows += other.tool_rows;
        self.tool_header_width += other.tool_header_width;
        self.reasoning_rows += other.reasoning_rows;
        self.deco_rows += other.deco_rows;
        self.padding_rows += other.padding_rows;
        self.meta_rows += other.meta_rows;
        self.meta_width += other.meta_width;
    }

    pub fn deco(rows: u32) -> Self {
        Self {
            deco_rows: rows,
            ..Self::default()
        }
    }

    pub fn add_text(&mut self, content: &str) {
        for line in content.lines() {
            self.text_lines += 1;
            self.text_width += UnicodeWidthStr::width(line) as u32;
        }
    }

    /// Height in rows at `width` (content width, excluding the scrollbar
    /// column). Approximate: refined to exact rows when the turn is rendered.
    pub fn height(&self, width: u16) -> u32 {
        let w = u32::from(width.max(1));
        let inner = w.saturating_sub(2 * u32::from(BLOCK_PADDING.0)).max(1);
        let text_wrap = self.text_lines.max(self.text_width.div_ceil(w));
        let tool_wrap = self.tool_count.max(self.tool_header_width.div_ceil(inner));
        let meta_wrap = if self.meta_rows == 0 {
            0
        } else {
            self.meta_rows.max(self.meta_width.div_ceil(w))
        };
        self.padding_rows
            .saturating_add(text_wrap)
            .saturating_add(tool_wrap)
            .saturating_add(self.tool_rows)
            .saturating_add(self.reasoning_rows)
            .saturating_add(self.deco_rows)
            .saturating_add(meta_wrap)
    }

    /// Build the estimate of a stored session message from its raw data —
    /// the lazy path: blocks are not materialized yet. Text runs interleave
    /// with the tools at their `after_tool` positions, mirroring
    /// `materialize_blocks`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_session_parts(
        role: Role,
        content: &str,
        tools: &[&ToolRecord],
        reasoning_count: usize,
        text_runs: &[TextSegment],
        summary_marker: bool,
        interrupted_marker: bool,
        meta: Option<&MessageMeta>,
    ) -> Self {
        let mut est = Self::default();
        match role {
            Role::User => {
                est.padding_rows = 2 * u32::from(BLOCK_PADDING.1);
                est.add_text(content);
            }
            Role::System => {
                est.deco_rows = 1;
                est.add_text(content);
            }
            Role::Assistant => {
                est.reasoning_rows = reasoning_count as u32 * (1 + 2 * u32::from(BLOCK_PADDING.1));
                if summary_marker {
                    est.deco_rows += 1;
                }
                let mut prev_tool = false;
                let mut run_i = 0usize;
                for (tool_idx, record) in tools.iter().enumerate() {
                    while let Some(run) = text_runs.get(run_i)
                        && (run.after_tool as usize) <= tool_idx
                    {
                        if !run.text.is_empty() {
                            est.padding_rows += 2 * u32::from(TEXT_PADDING.1);
                            est.add_text(&run.text);
                            prev_tool = false;
                        }
                        run_i += 1;
                    }
                    if prev_tool {
                        est.deco_rows += 1;
                    }
                    prev_tool = true;
                    est.add_tool(record);
                }
                if text_runs.is_empty() {
                    if content.is_empty() {
                        est.deco_rows += 1;
                    } else {
                        est.padding_rows += 2 * u32::from(TEXT_PADDING.1);
                        est.add_text(content);
                    }
                } else {
                    let mut any_text = false;
                    for run in &text_runs[run_i.min(text_runs.len())..] {
                        if !run.text.is_empty() {
                            est.padding_rows += 2 * u32::from(TEXT_PADDING.1);
                            est.add_text(&run.text);
                            any_text = true;
                        }
                    }
                    if !any_text && content.is_empty() {
                        est.deco_rows += 1;
                    }
                }
                if interrupted_marker {
                    est.deco_rows += 1;
                }
                add_meta_est(&mut est, meta);
            }
        }
        est.deco_rows += 1;
        est
    }

    fn add_tool(&mut self, record: &ToolRecord) {
        self.tool_count += 1;
        self.padding_rows += 2 * u32::from(BLOCK_PADDING.1);
        self.tool_header_width += u32::try_from(record.name.chars().count() + 1)
            .unwrap_or(u32::MAX)
            .saturating_add(UnicodeWidthStr::width(record.args_json.as_str()).min(120) as u32);
        // A collapsed multi-line title holds back its hidden lines: the row
        // every header is counted for plus the rest.
        self.tool_rows += title_rows_json(&record.name, &record.args_json, false).saturating_sub(1);
        self.tool_rows += output_row_est(record);
        if let Some(change) = &record.file_change {
            self.tool_rows += file_change_row_est(change);
        }
        self.tool_rows += u32::from(shows_elapsed(&record.name));
    }
}

/// Collapsed-visible output rows of a persisted tool call. `question` blocks
/// reload collapsed (no body rows); `todo` shows the tail of its item rows (or
/// of the raw output for a chapter overview); `run_shell` prefers the stderr
/// tail for display; `read_file` and `list_dir` show no body rows at all when
/// they succeeded.
fn output_row_est(record: &ToolRecord) -> u32 {
    match record.name.as_str() {
        // A subagent block is a single header row: its report and inner chat
        // live in the drawer, not the main chat.
        "question" | "subagent" => 0,
        "todo" => match parse_items(&record.output) {
            Some(items) => collapsed_rows(items.len() as u32),
            None => collapsed_rows(record.output.lines().count() as u32),
        },
        name if hides_output_when_collapsed(name) && record.ok => 0,
        name => {
            let display = if name == "run_shell" && !record.stderr.is_empty() {
                &record.stderr
            } else {
                &record.output
            };
            collapsed_rows(display.lines().count() as u32)
        }
    }
}

/// Rows a collapsed tool body shows: the last five rows plus a `… +N` hint.
pub(super) fn collapsed_rows(rows: u32) -> u32 {
    rows.min(5) + u32::from(rows > 5)
}

pub(super) fn file_change_row_est(change: &FileChange) -> u32 {
    match change {
        FileChange::Edit { diff, .. } => 1 + diff.len() as u32,
        FileChange::Write { content, .. } => 1 + content.lines().count() as u32,
        FileChange::Delete { .. } => 1,
        FileChange::Patch { files } => files
            .iter()
            .map(|file| {
                1 + match (&file.kind, &file.moved_to) {
                    (PatchFileKind::Add, _) => {
                        file.new.as_deref().unwrap_or_default().lines().count() as u32
                    }
                    (PatchFileKind::Update, Some(_)) => {
                        file.new.as_deref().unwrap_or_default().lines().count() as u32
                    }
                    (PatchFileKind::Update, None) => file.diff.len() as u32,
                    (PatchFileKind::Delete, _) => 0,
                }
            })
            .sum(),
    }
}

/// The dimmed metadata footer under an assistant turn: how long the turn took
/// and which model — under which scene — produced it, e.g.
/// `Took 12.4s · anthropic/claude-sonnet-4-5 (plan)`. `None` when neither is
/// known (a user row, an imported session, pre-attribution data), so nothing
/// renders; a turn that knows only one of the two shows just that one. The
/// label is muted and the values dim — the tool `Took …` meta row's shape — so
/// timing never competes with the turn's content.
pub fn meta_line(meta: &MessageMeta) -> Option<Line<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    if let Some(ms) = meta.duration_ms {
        spans.push(Span::raw("Took ").fg(theme::text_muted()).italic());
        spans.push(
            Span::raw(format_duration_ms(ms))
                .fg(theme::text_dim())
                .italic(),
        );
    }
    if let Some(code) = meta.model_code.as_deref() {
        if !spans.is_empty() {
            spans.push(Span::raw(" · ").fg(theme::text_muted()).italic());
        }
        let label = match meta.scene_name() {
            Some(scene) => format!("{code} ({scene})"),
            None => code.to_string(),
        };
        spans.push(Span::raw(label).fg(theme::text_dim()).italic());
    }
    (!spans.is_empty()).then(|| Line::from(spans))
}

/// Fold a turn's footer into an estimate, mirroring the single unpadded row
/// [`meta_line`] renders.
fn add_meta_est(est: &mut TurnEst, meta: Option<&MessageMeta>) {
    let Some(line) = meta.and_then(meta_line) else {
        return;
    };
    est.meta_rows = 1;
    est.meta_width = line
        .spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()) as u32)
        .sum();
}

/// One projected segment of a turn with its measured height and the row
/// offset at which it starts within the turn.
pub struct TurnSeg {
    pub segment: Segment,
    pub start: u32,
    pub height: u32,
}

/// A rendered turn: its projected segments with per-segment layout, total
/// height, and hit regions — valid for one (width, block revision, env
/// revision) combination.
pub struct TurnCache {
    pub width: u16,
    pub rev: u64,
    pub env_rev: u64,
    pub segs: Vec<TurnSeg>,
    pub height: u32,
    pub hits: Vec<HitRegion>,
    /// Row span of every block within the turn, in block-index order. Focus
    /// navigation and the focused-block bar read the span of one block.
    pub block_spans: Vec<BlockSpan>,
    /// Segments whose content animates per spinner frame (a thinking header,
    /// a running tool header, the working placeholder): re-rendered in place
    /// by [`TurnData::refresh_spinners`] without invalidating the cache.
    pub spinners: Vec<SpinnerSlot>,
}

/// A block's content-space row range within its turn: `start..end`.
#[derive(Debug, Clone, Copy, Default)]
pub struct BlockSpan {
    pub start: u32,
    pub end: u32,
}

/// Where a spinner-bearing segment's content comes from at repaint time.
#[derive(Clone)]
pub enum SpinnerSource {
    /// Re-render `blocks[i]`'s `sub`-th segment.
    Block(usize),
    /// Re-render the synthesized working placeholder.
    Working,
}

#[derive(Clone)]
pub struct SpinnerSlot {
    /// Index of the segment in [`TurnCache::segs`].
    pub seg: usize,
    /// Index of the segment within the source block's view (0 for the
    /// single-segment tool/reasoning/working segments).
    sub: usize,
    source: SpinnerSource,
}

impl TurnCache {
    pub fn matches(&self, width: u16, rev: u64, env_relevant: bool, env_rev: u64) -> bool {
        self.width == width && self.rev == rev && (!env_relevant || self.env_rev == env_rev)
    }
}

/// Per-turn decoration switches used at render time.
#[derive(Debug, Clone, Copy)]
pub struct TurnFlags {
    pub in_flight: bool,
    pub interrupted_marker: bool,
}

/// One conversation turn in the virtualized chat: either a live TEA block
/// list (`blocks`), a lazy slot backed by the stored session (`blocks: None`,
/// height estimated from `est`), or anything in between (materialized but not
/// currently rendered). Block mutations bump `rev`, which invalidates the
/// rendered cache; spinner ticks do not — they repaint only the segments the
/// [`SpinnerSlot`]s address.
pub struct TurnData {
    pub role: Role,
    pub blocks: Option<Vec<Block>>,
    pub est: TurnEst,
    /// The turn's footer metadata — the model and scene it ran under, and how
    /// long it took. `None` for user turns, rows without attribution, and a
    /// live turn until the core reports its own just before the turn's
    /// terminal event. Held here (not in the blocks) so it survives a lazy
    /// slot's materialization and eviction.
    pub meta: Option<MessageMeta>,
    pub cache: Option<TurnCache>,
    /// Last exactly measured layout height at a given content width. Kept
    /// across cache invalidation and eviction so a turn's layout height never
    /// flips back to the rough estimate — estimate↔exact flapping made the
    /// total (and with it the scroll position) jump around while streaming.
    measured: Option<(u16, u32)>,
    pub rev: u64,
    pub env_relevant: bool,
}

impl TurnData {
    pub fn new(role: Role) -> Self {
        Self {
            role,
            blocks: Some(Vec::new()),
            est: TurnEst::default(),
            meta: None,
            cache: None,
            measured: None,
            rev: 0,
            env_relevant: false,
        }
    }

    /// A lazy slot backed by the stored session: no blocks, height from the
    /// precomputed estimate, footer metadata straight from the session's
    /// per-turn map.
    pub fn lazy(role: Role, est: TurnEst, meta: Option<MessageMeta>) -> Self {
        Self {
            role,
            blocks: None,
            env_relevant: est.tool_count > 0,
            est,
            meta,
            cache: None,
            measured: None,
            rev: 0,
        }
    }

    /// Install the turn's footer metadata. The live path lands this just
    /// before the turn's terminal event, while the turn is still in flight;
    /// the commit's own `refresh_est` folds it into the height, and a lazy
    /// slot is built with it already inside `est` — so a turn without blocks
    /// is never re-estimated from blocks it does not have.
    pub fn set_meta(&mut self, meta: Option<MessageMeta>) {
        self.meta = meta;
        if self.blocks.is_some() {
            self.rev += 1;
            self.refresh_est(false);
        }
    }

    /// Install a live block list (streaming paths) and refresh the estimate.
    pub fn set_blocks(&mut self, blocks: Vec<Block>, interrupted_marker: bool) {
        self.blocks = Some(blocks);
        self.refresh_est(interrupted_marker);
    }

    /// Materialize the turn's blocks and apply the persisted expansion
    /// side-sets so blocks evicted while expanded come back expanded — the
    /// body's rows (`toggled`) and a multi-line title's hidden lines
    /// (`title_toggled`) independently.
    pub fn materialize(
        &mut self,
        build: impl FnOnce() -> Vec<Block>,
        toggled: &BTreeSet<(usize, usize)>,
        title_toggled: &BTreeSet<(usize, usize)>,
        code_collapsed: &BTreeSet<(usize, usize)>,
        turn_idx: usize,
        interrupted_marker: bool,
    ) {
        let mut blocks = build();
        for (idx, block) in blocks.iter_mut().enumerate() {
            if toggled.contains(&(turn_idx, idx)) {
                block.set_expanded(true);
            }
            if title_toggled.contains(&(turn_idx, idx)) {
                block.set_title_expanded(true);
            }
            // Code is expanded unless the reader collapsed it, so the set is a
            // record of *collapsing* rather than of expanding.
            if code_collapsed.contains(&(turn_idx, idx)) {
                block.set_code_expanded(false);
            }
        }
        self.blocks = Some(blocks);
        self.refresh_est(interrupted_marker);
    }

    pub fn refresh_est(&mut self, interrupted_marker: bool) {
        let mut est = TurnEst::default();
        let mut prev_tool = false;
        let mut has_text = false;
        for block in self.blocks.iter().flatten() {
            let is_tool = block.is_tool();
            if is_tool && prev_tool {
                est.deco_rows += 1;
            }
            prev_tool = is_tool;
            has_text |= block.is_text();
            est.add(&block.est());
        }
        if self.role == Role::Assistant && !has_text {
            est.deco_rows += 1;
        }
        if interrupted_marker && self.role == Role::Assistant {
            est.deco_rows += 1;
        }
        est.deco_rows += 1;
        if self.role == Role::Assistant {
            add_meta_est(&mut est, self.meta.as_ref());
        }
        self.est = est;
        self.env_relevant = est.tool_count > 0;
    }

    pub fn append_text(&mut self, content: String) {
        let appends = matches!(
            self.blocks.as_deref().and_then(|blocks| blocks.last()),
            Some(Block::Text(_))
        );
        if appends {
            if let Some(block) = self.blocks.as_mut().and_then(|blocks| blocks.last_mut()) {
                block.update(BlockMessage::Text(TextMessage::Append(content)));
            }
        } else {
            self.finish_thinking();
            if let Some(blocks) = self.blocks.as_mut() {
                blocks.push(Block::Text(TextBlock::new(content)));
            }
        }
        self.rev += 1;
        self.refresh_est(false);
    }

    pub fn append_reasoning(&mut self, content: String) {
        let appends = matches!(
            self.blocks.as_deref().and_then(|blocks| blocks.last()),
            Some(Block::Reasoning(_))
        );
        if appends {
            if let Some(block) = self.blocks.as_mut().and_then(|blocks| blocks.last_mut()) {
                block.update(BlockMessage::Reasoning(ReasoningMessage::Append(content)));
            }
        } else if let Some(blocks) = self.blocks.as_mut() {
            blocks.push(Block::Reasoning(ReasoningBlock::new(content)));
        }
        self.rev += 1;
        self.refresh_est(false);
    }

    pub fn push_block(&mut self, block: Block) {
        if let Some(blocks) = self.blocks.as_mut() {
            blocks.push(block);
        }
        self.finish_thinking();
        self.rev += 1;
        self.refresh_est(false);
    }

    pub fn finish_thinking(&mut self) {
        for block in self.blocks.iter_mut().flatten() {
            if matches!(block, Block::Reasoning(_)) {
                block.update(BlockMessage::Reasoning(ReasoningMessage::Finish));
            }
        }
    }

    /// Terminalize the tool calls that were still running when the turn was
    /// cut: each becomes a killed block, keeping its streamed output. A rev
    /// bump invalidates the cache so the spinners stop on the next paint.
    pub fn kill_running_tools(&mut self) {
        let mut killed = false;
        for block in self.blocks.iter_mut().flatten() {
            killed |= block.update(BlockMessage::Tool(ToolMessage::Kill));
        }
        if killed {
            self.rev += 1;
        }
    }

    /// Drop the tool blocks whose calls were cut off with a failed attempt
    /// (running or still queued): the retried request re-issues whatever it
    /// still needs, and the stored reply keeps only the calls that returned,
    /// so the live turn must not keep a dead spinner in a reply that is going
    /// to look uninterrupted.
    pub fn drop_cut_tools(&mut self) {
        if let Some(blocks) = self.blocks.as_mut() {
            let before = blocks.len();
            blocks.retain(|block| !block.tool_is_active());
            if blocks.len() != before {
                self.rev += 1;
            }
        }
    }

    /// Current layout height: exact from a fresh render cache, otherwise the
    /// last measurement taken at this width, otherwise the O(1) estimate.
    /// The measurement fallback keeps heights stable when the cache is stale
    /// (spinner tick, diagnostics pump) or evicted — only turns never
    /// rendered at the current width use the estimate.
    pub fn height(&self, width: u16, env_rev: u64) -> u32 {
        if let Some(cache) = &self.cache
            && cache.matches(width, self.rev, self.env_relevant, env_rev)
        {
            return cache.height;
        }
        if let Some((measured_width, height)) = self.measured
            && measured_width == width
        {
            return height;
        }
        self.est.height(width)
    }

    pub fn cache_is_stale(&self, width: u16, env_rev: u64) -> bool {
        match &self.cache {
            Some(cache) => !cache.matches(width, self.rev, self.env_relevant, env_rev),
            None => true,
        }
    }

    pub fn ensure_cache(
        &mut self,
        turn_idx: usize,
        width: u16,
        env: &ChatEnv,
        env_rev: u64,
        flags: TurnFlags,
    ) {
        if self.blocks.is_none() {
            return;
        }
        if self.cache_is_stale(width, env_rev) {
            let cache = render_turn_cache(self, turn_idx, flags, width, env, env_rev);
            if let Some(cache) = &cache {
                self.measured = Some((width, cache.height));
            }
            self.cache = cache;
        }
    }

    pub fn cache(&self) -> Option<&TurnCache> {
        self.cache.as_ref()
    }

    /// Whether any tool block in this turn is still running (drives spinner
    /// repaints of a committed turn's straggler).
    pub fn has_running_tool(&self) -> bool {
        self.blocks
            .as_deref()
            .is_some_and(|blocks| blocks.iter().any(Block::tool_is_running))
    }

    /// Repaint the spinner-bearing segments in place: re-render only their
    /// segments from the blocks and swap them into the cache. Layout is
    /// untouched — a spinner segment is a single row — and a mismatch falls
    /// back to a full rebuild via `rev`.
    pub fn refresh_spinners(&mut self, env: &ChatEnv) {
        let Some(cache) = self.cache.as_ref() else {
            return;
        };
        if cache.spinners.is_empty() {
            return;
        }
        let slots = cache.spinners.clone();
        let width = cache.width;
        let mut replacements: Vec<(usize, Segment)> = Vec::with_capacity(slots.len());
        let mut stale = self.blocks.is_none();
        if !stale {
            let blocks = self.blocks.as_deref().expect("checked above");
            for slot in slots {
                let view = match &slot.source {
                    SpinnerSource::Working => Block::Working.view(width, env),
                    SpinnerSource::Block(block_idx) => match blocks.get(*block_idx) {
                        Some(block) => block.view(width, env),
                        None => {
                            stale = true;
                            break;
                        }
                    },
                };
                let Some(segment) = view.into_iter().nth(slot.sub) else {
                    stale = true;
                    break;
                };
                let height = segment.measure(width);
                match cache.segs.get(slot.seg) {
                    Some(existing) if existing.height == height => {}
                    _ => {
                        stale = true;
                        break;
                    }
                }
                replacements.push((slot.seg, segment));
            }
        }
        if stale {
            self.rev += 1;
            if let Some(cache) = self.cache.as_mut() {
                cache.spinners.clear();
            }
            return;
        }
        let cache = self.cache.as_mut().expect("checked above");
        for (seg, segment) in replacements {
            cache.segs[seg].segment = segment;
        }
    }
}

/// Render the turn's blocks into segments with per-segment layout: spacer
/// rows between consecutive backgrounded blocks, the working/tool-only
/// placeholder for text-less assistant turns, the interrupted marker, and a
/// trailing spacer separating turns. Hit regions are recorded here so clicks
/// resolve without re-rendering.
pub fn render_turn_cache(
    turn: &TurnData,
    turn_idx: usize,
    flags: TurnFlags,
    width: u16,
    env: &ChatEnv,
    env_rev: u64,
) -> Option<TurnCache> {
    let blocks = turn.blocks.as_deref()?;
    let mut segs: Vec<TurnSeg> = Vec::new();
    let mut hits: Vec<HitRegion> = Vec::new();
    let mut spinners: Vec<SpinnerSlot> = Vec::new();
    let mut block_spans: Vec<BlockSpan> = Vec::with_capacity(blocks.len());
    let mut y = 0u32;
    let mut prev_bg = false;
    for (block_idx, block) in blocks.iter().enumerate() {
        if block.is_tool() && prev_bg {
            y = push_measured(&mut segs, Segment::spacer(), y, width);
            prev_bg = false;
        }
        let block_start = y;
        let addr = BlockAddr {
            turn: turn_idx,
            block: block_idx,
        };
        let spinner = block.spinner_bearing();
        let first_seg = segs.len();
        for (i, mut segment) in block.view(width, env).into_iter().enumerate() {
            match block {
                Block::Tool(_) => segment.hit = Some(addr),
                Block::Reasoning(_) if i == 0 => segment.hit = Some(addr),
                _ => {}
            }
            let height = segment.measure(width);
            // A tool whose title outgrew the collapse cap carries its own
            // control: its header rows toggle the title's hidden lines instead
            // of the body. Pushed ahead of the block-wide region so the more
            // specific target wins the hit test.
            if block.title_collapsible() {
                let rows = segment.chunk_rows(0, width);
                let pad = u32::from(segment.padding.1);
                hits.push(HitRegion {
                    start: y + pad,
                    end: y + pad + rows,
                    addr,
                    kind: HitKind::Title,
                });
            }
            // A code listing past the collapse cap carries the same kind of
            // control: its own rows toggle the code, not the output. The
            // listing is the segment's second chunk (the header is the first),
            // so its rows start after the header's.
            if block.code_collapsible() {
                let header_rows = segment.chunk_rows(0, width);
                let mut code_rows = segment.chunk_rows(1, width);
                // Collapsed, the hint row (and the blank row after it) belongs
                // to the control; expanded, that gap separates the listing from
                // the output and must not swallow the click.
                if !block.is_code_expanded() {
                    code_rows += segment.chunk_rows(2, width);
                }
                let pad = u32::from(segment.padding.1);
                hits.push(HitRegion {
                    start: y + pad + header_rows,
                    end: y + pad + header_rows + code_rows,
                    addr,
                    kind: HitKind::Code,
                });
            }
            if segment.hit.is_some() {
                hits.push(HitRegion {
                    start: y,
                    end: y + height,
                    addr,
                    kind: HitKind::Body,
                });
            }
            // Media blocks stamp per-image rows (offset by the segment's top
            // padding row) so a click opens the viewer at that image.
            let media_hits = std::mem::take(&mut segment.media_hits);
            if !media_hits.is_empty() {
                let pad = u32::from(segment.padding.1);
                for media in &media_hits {
                    hits.push(HitRegion {
                        start: y + pad + media.from,
                        end: y + pad + media.to,
                        addr,
                        kind: HitKind::Media(media.slot),
                    });
                }
            }
            prev_bg = segment.bg.is_some();
            y = push_segment(&mut segs, segment, y, height);
        }
        if spinner && first_seg < segs.len() {
            spinners.push(SpinnerSlot {
                seg: first_seg,
                sub: 0,
                source: SpinnerSource::Block(block_idx),
            });
        }
        block_spans.push(BlockSpan {
            start: block_start,
            end: y,
        });
    }
    let has_text = blocks.iter().any(Block::is_text);
    let thinking_now = flags.in_flight && blocks.last().is_some_and(Block::is_thinking);
    if turn.role == Role::Assistant && !has_text && !thinking_now {
        let placeholder = if flags.in_flight {
            Block::Working
        } else {
            Block::ToolOnlyNote
        };
        for segment in placeholder.view(width, env) {
            let seg_idx = segs.len();
            y = push_measured(&mut segs, segment, y, width);
            if matches!(placeholder, Block::Working) && seg_idx < segs.len() {
                spinners.push(SpinnerSlot {
                    seg: seg_idx,
                    sub: 0,
                    source: SpinnerSource::Working,
                });
            }
        }
    }
    if flags.interrupted_marker && turn.role == Role::Assistant {
        for segment in Block::Interrupted.view(width, env) {
            y = push_measured(&mut segs, segment, y, width);
        }
    }
    if turn.role == Role::Assistant
        && let Some(line) = turn.meta.as_ref().and_then(meta_line)
    {
        y = push_measured(&mut segs, Segment::plain(vec![line]), y, width);
    }
    y = push_measured(&mut segs, Segment::spacer(), y, width);
    Some(TurnCache {
        width,
        rev: turn.rev,
        env_rev,
        segs,
        height: y,
        hits,
        block_spans,
        spinners,
    })
}

fn push_segment(segs: &mut Vec<TurnSeg>, segment: Segment, y: u32, height: u32) -> u32 {
    segs.push(TurnSeg {
        segment,
        start: y,
        height,
    });
    y + height
}

fn push_measured(segs: &mut Vec<TurnSeg>, segment: Segment, y: u32, width: u16) -> u32 {
    let height = segment.measure(width);
    push_segment(segs, segment, y, height)
}

/// Paint the visible rows of a rendered turn: `turn_y` is the turn's content
/// offset and `scroll_y` the viewport top, both in content rows.
pub fn paint_turn(
    cache: &TurnCache,
    turn_y: u32,
    scroll_y: u32,
    clip: Rect,
    content_width: u16,
    buf: &mut Buffer,
) {
    let viewport_bottom = scroll_y + u32::from(clip.height);
    for seg in &cache.segs {
        let top = turn_y + seg.start;
        if top >= viewport_bottom {
            break;
        }
        if top + seg.height <= scroll_y {
            continue;
        }
        seg.segment
            .paint(clip, scroll_y, top, seg.height, content_width, buf);
    }
}

/// Map a content-space row to its turn index and the offset within that turn.
pub fn locate(heights: &[u32], y: u32) -> (usize, u32) {
    let mut start = 0u32;
    for (i, h) in heights.iter().enumerate() {
        let end = start + *h;
        if y < end {
            return (i, y - start);
        }
        start = end;
    }
    (
        heights.len().saturating_sub(1),
        heights.last().copied().unwrap_or(0),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use shuvarie_core::DiagnosticInfo;

    use super::*;
    use crate::tui::session::blocks::ToolBlock;

    fn env() -> ChatEnv<'static> {
        ChatEnv {
            lsp_diagnostics: &DIAGS,
            rev: 0,
            media: crate::tui::session::media::shared_test_store(),
        }
    }

    static DIAGS: BTreeMap<String, Vec<DiagnosticInfo>> = BTreeMap::new();

    fn seg_contents(cache: &TurnCache, index: usize) -> Vec<String> {
        cache.segs[index]
            .segment
            .flattened()
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.clone())
                    .collect::<String>()
            })
            .collect()
    }

    /// The code listing and the output preview are separate click targets: a
    /// `codemode` block whose script collapses must not have its code region
    /// cover the output, or a click meant for the output toggles the code.
    ///
    /// This regressed once: `body.fixed` appends to a trailing `Fixed` chunk,
    /// and a short listing materializes as one, so the separator and the whole
    /// collapsed output merged into the code's chunk — and the region the turn
    /// renderer derives from that chunk covered both.
    #[test]
    fn a_codemode_blocks_code_and_output_hit_regions_do_not_overlap() {
        let mut turn = TurnData::new(Role::Assistant);
        let script = (1..=13)
            .map(|i| format!("let v{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let output = (1..=8)
            .map(|i| format!("result row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut block = ToolBlock::new(
            "codemode",
            serde_json::json!({ "script": script }).to_string(),
            None,
        );
        block.update(crate::tui::session::blocks::ToolMessage::Finish {
            ok: true,
            output,
            stderr: String::new(),
            file_change: None,
            duration_ms: 5,
        });
        turn.set_blocks(vec![Block::Tool(Box::new(block))], false);
        turn.ensure_cache(
            0,
            80,
            &env(),
            0,
            TurnFlags {
                in_flight: false,
                interrupted_marker: false,
            },
        );
        let cache = turn.cache().expect("cache");
        let code = cache
            .hits
            .iter()
            .find(|hit| matches!(hit.kind, HitKind::Code))
            .expect("a 13-line script carries a code control");
        let body = cache
            .hits
            .iter()
            .find(|hit| matches!(hit.kind, HitKind::Body))
            .expect("the block is clickable");

        // The region is exactly the listing's rows: not the output's too.
        assert_eq!(
            code.end - code.start,
            13,
            "the code region is the script's 13 rows, not the output's too"
        );
        assert!(
            code.start >= body.start && code.end < body.end,
            "the code region must sit strictly inside the block, with the \
             output's rows after it: code {:?} block {:?}",
            (code.start, code.end),
            (body.start, body.end)
        );
    }

    #[test]
    fn refresh_spinners_swaps_only_spinner_segments() {
        let mut turn = TurnData::new(Role::Assistant);
        turn.set_blocks(
            vec![
                Block::Text(crate::tui::session::blocks::TextBlock::new("body line")),
                Block::Tool(Box::new(ToolBlock::new(
                    "run_shell",
                    r#"{"command":"ls"}"#.to_string(),
                    None,
                ))),
                Block::Reasoning(ReasoningBlock::new("thinking hard")),
            ],
            false,
        );
        turn.ensure_cache(
            0,
            80,
            &env(),
            0,
            TurnFlags {
                in_flight: true,
                interrupted_marker: false,
            },
        );
        let cache = turn.cache().expect("cache");
        assert_eq!(
            cache.spinners.len(),
            2,
            "running tool + thinking header must hold slots"
        );
        let rev_before = turn.rev;
        let before: Vec<Vec<String>> = (0..cache.segs.len())
            .map(|i| seg_contents(cache, i))
            .collect();
        let heights: Vec<u32> = cache.segs.iter().map(|seg| seg.height).collect();
        turn.refresh_spinners(&env());
        assert_eq!(turn.rev, rev_before, "refresh must not bump rev");
        let cache = turn.cache().expect("cache");
        let heights_after: Vec<u32> = cache.segs.iter().map(|seg| seg.height).collect();
        assert_eq!(heights, heights_after, "layout must be untouched");
        let spinner_segs: Vec<usize> = cache.spinners.iter().map(|slot| slot.seg).collect();
        for (i, content) in before.iter().enumerate() {
            let after = seg_contents(cache, i);
            if spinner_segs.contains(&i) {
                // the header re-rendered at the same wall-clock frame; same
                // glyph, same text (or the elapsed second advanced).
                assert_eq!(content.first(), after.first(), "header rows stay single");
            } else {
                assert_eq!(*content, after, "segment {i} must be untouched");
            }
        }
    }

    #[test]
    fn refresh_spinners_without_cache_is_a_noop() {
        let mut turn = TurnData::lazy(Role::User, TurnEst::default(), None);
        turn.refresh_spinners(&env());
        assert!(turn.cache().is_none());
    }

    fn meta(model: Option<&str>, scene: Option<&str>, duration_ms: Option<u64>) -> MessageMeta {
        MessageMeta {
            model_code: model.map(str::to_string),
            scene: scene.map(str::to_string),
            duration_ms,
        }
    }

    fn meta_text(meta: &MessageMeta) -> Option<String> {
        meta_line(meta).map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        })
    }

    #[test]
    fn meta_line_joins_duration_and_model() {
        assert_eq!(
            meta_text(&meta(
                Some("anthropic/claude-sonnet-4-5"),
                Some("plan"),
                Some(12_400)
            ))
            .as_deref(),
            Some("Took 12.4s · anthropic/claude-sonnet-4-5 (plan)")
        );
        // The Default scene annotates nothing.
        assert_eq!(
            meta_text(&meta(
                Some("anthropic/claude-sonnet-4-5"),
                None,
                Some(12_400)
            ))
            .as_deref(),
            Some("Took 12.4s · anthropic/claude-sonnet-4-5")
        );
        // A long turn reads in minutes, like every other duration label.
        assert_eq!(
            meta_text(&meta(Some("acme/worker"), None, Some(133_000))).as_deref(),
            Some("Took 2m 13s · acme/worker")
        );
    }

    #[test]
    fn meta_line_shows_whatever_it_knows() {
        // Imported and pre-attribution rows keep their timing.
        assert_eq!(
            meta_text(&meta(None, None, Some(4_500))).as_deref(),
            Some("Took 4.5s")
        );
        // A model recorded without timing still names itself.
        assert_eq!(
            meta_text(&meta(Some("zai-org/glm-5"), Some("plan"), None)).as_deref(),
            Some("zai-org/glm-5 (plan)")
        );
        // Nothing known: nothing renders, and a scene alone annotates nothing
        // — a model name is what a scene qualifies.
        assert_eq!(meta_text(&meta(None, None, None)), None);
        assert_eq!(
            meta_text(&meta(Some("m"), Some(""), None)).as_deref(),
            Some("m")
        );
    }

    #[test]
    fn meta_est_wraps_a_narrow_footer_like_the_rendered_row() {
        let meta = meta(
            Some("anthropic/claude-sonnet-4-5"),
            Some("plan"),
            Some(12_400),
        );
        let mut est = TurnEst::default();
        add_meta_est(&mut est, Some(&meta));
        assert_eq!(est.meta_rows, 1);
        let footer_width = 47;
        assert_eq!(est.meta_width, footer_width);
        assert_eq!(est.height(80), 1, "one row where it fits");
        assert_eq!(
            est.height(24),
            footer_width.div_ceil(24),
            "the estimate predicts the narrow wrap"
        );
        // A turn without metadata keeps its height untouched.
        let mut bare = TurnEst::default();
        add_meta_est(&mut bare, None);
        assert_eq!(bare, TurnEst::default());
    }
}
