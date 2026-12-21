use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use ratatui::{
    prelude::*,
    widgets::{Paragraph, Wrap},
};
use shuvarie_llm::{DiffLine, DiffLineKind};
use unicode_width::UnicodeWidthStr;

use crate::tui::theme;

/// Horizontal + vertical inset applied inside a block's background rect: the
/// bg fills the full rows while the text renders one padding row down and the
/// same amount inset on each side.
pub const BLOCK_PADDING: (u16, u16) = (2, 1);

/// Vertical-only inset for a bare text block: one blank row above and below
/// the content, no background, no side inset.
pub const TEXT_PADDING: (u16, u16) = (0, 1);

/// The text width a segment's body occupies at `content_width`: the content
/// width minus the horizontal padding, at least one column. Chunk counts are
/// built at exactly this width (see [`SlicedChunk`]), so a block whose body is
/// inset must build them through here rather than at the outer content width.
pub(crate) fn text_width(content_width: u16, padding: (u16, u16)) -> u16 {
    content_width.saturating_sub(2 * padding.0).max(1)
}

/// Source-row runs longer than this render as a sliced chunk whose rows
/// materialize only when painted; shorter runs stay fully materialized.
pub(crate) const CHUNK_ROWS: u32 = 48;

/// Address of a block inside the chat: the turn index and the block index
/// within that turn. Turn indices past the committed turns address the
/// in-flight turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockAddr {
    pub turn: usize,
    pub block: usize,
}

/// What a click on a hit region resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitKind {
    /// Toggle the block's body rows: its output preview.
    Body,
    /// Toggle a tool header's title lines: a multi-line title (a `run_shell`
    /// command with line feeds) collapses and expands on its own control.
    Title,
    /// Toggle a tool's code listing: a `codemode` script collapses and expands
    /// on its own control, independently of the output below it.
    Code,
    /// Open the media viewer at the addressed image slot.
    Media(u16),
}

/// Row range (within a turn) covered by a hit target, with the addressed
/// block. Recorded at render time; translated by the turn's content offset at
/// click time. `kind` says what the click does and, for media, which image of
/// the block's strip it addresses.
#[derive(Debug, Clone)]
pub struct HitRegion {
    pub start: u32,
    pub end: u32,
    pub addr: BlockAddr,
    pub kind: HitKind,
}

/// Rows of a `\n`-separated string addressable by index: byte offsets of the
/// row starts, so a row window materializes without touching the rest.
#[derive(Clone)]
pub struct TextRows {
    text: Rc<str>,
    offsets: Rc<[u32]>,
}

impl TextRows {
    pub fn new(text: impl Into<Rc<str>>) -> Self {
        let text: Rc<str> = text.into();
        let mut offsets = Vec::new();
        let mut start = 0u32;
        for (i, byte) in text.as_bytes().iter().enumerate() {
            if *byte == b'\n' {
                offsets.push(start);
                start = i as u32 + 1;
            }
        }
        if start < text.len() as u32 {
            offsets.push(start);
        }
        Self {
            text,
            offsets: offsets.into(),
        }
    }

    pub fn row_count(&self) -> u32 {
        self.offsets.len() as u32
    }

    /// Row text with its trailing `\r` dropped, mirroring `str::lines()`.
    fn row_str(&self, index: u32) -> &str {
        let start = self.offsets[index as usize] as usize;
        let end = self.offsets.get(index as usize + 1).map_or_else(
            || {
                if self.text.ends_with('\n') {
                    self.text.len() - 1
                } else {
                    self.text.len()
                }
            },
            |off| *off as usize - 1,
        );
        strip_row_break(&self.text[start..end])
    }
}

fn strip_row_break(row: &str) -> &str {
    row.strip_suffix('\r').unwrap_or(row)
}

/// A row-addressable projection of block content: how many source rows it has
/// and how one row renders. Styling happens at materialization time so only
/// painted rows build lines.
#[derive(Clone)]
pub enum BodySource {
    /// One styled span per row behind an optional fixed prefix (tool output
    /// rows, reasoning bodies).
    Text {
        rows: TextRows,
        prefix: &'static str,
        style: Style,
    },
    /// Numbered file-content rows (`    12 code`).
    Numbered { rows: TextRows },
    /// Highlighted code rows behind a line-number gutter: what [`Numbered`]
    /// shows for plain contents, with the spans syntect produced.
    ///
    /// `numbered` counts the leading rows that *are* code. Any rows after it (a
    /// `… +N more lines` hint) keep the gutter's width but carry no number, so
    /// they align under the code without claiming to be a line of it.
    ///
    /// [`Numbered`]: BodySource::Numbered
    Code {
        lines: Rc<[Line<'static>]>,
        numbered: usize,
    },
    /// Diff rows: gutter numbers, a kind marker, and the row text.
    Diff { lines: Rc<[DiffLine]> },
    /// Pre-rendered styled lines (markdown output) shared through an `Rc`;
    /// a row materializes by cloning only the painted window's lines.
    Lines { lines: Rc<[Line<'static>]> },
}

impl BodySource {
    pub fn row_count(&self) -> u32 {
        match self {
            BodySource::Text { rows, .. } | BodySource::Numbered { rows } => rows.row_count(),
            BodySource::Diff { lines } => lines.len() as u32,
            BodySource::Lines { lines } => lines.len() as u32,
            BodySource::Code { lines, .. } => lines.len() as u32,
        }
    }

    /// The plain text of one rendered row: the concatenation of the styled
    /// line's span contents. Wrap counting runs against this text.
    pub(crate) fn row_text(&self, index: u32) -> String {
        match self {
            BodySource::Text { rows, prefix, .. } => {
                format!("{prefix}{}", rows.row_str(index))
            }
            BodySource::Numbered { rows } => {
                format!("    {:>4} {}", index + 1, rows.row_str(index))
            }
            BodySource::Diff { lines } => diff_row_text(&lines[index as usize]),
            BodySource::Lines { lines } => lines[index as usize]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect(),
            BodySource::Code { lines, numbered } => {
                format!(
                    "{}{}",
                    code_gutter(index, *numbered),
                    code_text(&lines[index as usize])
                )
            }
        }
    }

    /// The copy text of one source row: the logical content without layout
    /// decoration — code without the number gutter, diffs without the
    /// gutter columns, everything else as shown.
    pub(crate) fn row_copy_text(&self, index: u32) -> String {
        match self {
            BodySource::Text { rows, prefix, .. } => {
                format!("{prefix}{}", rows.row_str(index))
            }
            BodySource::Numbered { rows } => rows.row_str(index).to_string(),
            BodySource::Code { lines, .. } => code_text(&lines[index as usize]),
            BodySource::Diff { lines } => diff_row_copy_text(&lines[index as usize]),
            BodySource::Lines { lines } => lines[index as usize]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect(),
        }
    }

    pub(crate) fn row(&self, index: u32) -> Line<'static> {
        match self {
            BodySource::Text {
                rows,
                prefix,
                style,
            } => Line::from(Span::styled(
                format!("{prefix}{}", rows.row_str(index)),
                *style,
            )),
            BodySource::Numbered { rows } => Line::from(vec![
                Span::raw(format!("    {:>4} ", index + 1)).fg(theme::text_muted()),
                Span::raw(rows.row_str(index).to_string()).fg(theme::text_dim()),
            ]),
            BodySource::Diff { lines } => diff_row_line(&lines[index as usize]),
            BodySource::Lines { lines } => lines[index as usize].clone(),
            BodySource::Code { lines, numbered } => {
                let mut spans =
                    vec![Span::raw(code_gutter(index, *numbered)).fg(theme::text_muted())];
                spans.extend(lines[index as usize].spans.iter().cloned());
                Line::from(spans)
            }
        }
    }
}

fn diff_row_text(line: &DiffLine) -> String {
    if line.kind == DiffLineKind::Ellipsis {
        return "    …".to_string();
    }
    let marker = match line.kind {
        DiffLineKind::Add => "+",
        DiffLineKind::Remove => "-",
        _ => " ",
    };
    let old_num = gutter_number(line.old_line);
    let new_num = gutter_number(line.new_line);
    let text = line.text.trim_end_matches(['\r', '\n']);
    format!("  {old_num} {new_num} {marker}{text}")
}

fn diff_row_copy_text(line: &DiffLine) -> String {
    if line.kind == DiffLineKind::Ellipsis {
        return String::new();
    }
    let marker = match line.kind {
        DiffLineKind::Add => "+",
        DiffLineKind::Remove => "-",
        DiffLineKind::Context => " ",
        DiffLineKind::Ellipsis => unreachable!(),
    };
    let text = line.text.trim_end_matches(['\r', '\n']);
    format!("{marker}{text}")
}

fn diff_row_line(line: &DiffLine) -> Line<'static> {
    if line.kind == DiffLineKind::Ellipsis {
        return Line::from(Span::raw("    …").fg(theme::text_muted()));
    }
    let (marker, fg, emph_bg) = match line.kind {
        DiffLineKind::Add => ("+", theme::success(), Some(theme::diff_add_emph_bg())),
        DiffLineKind::Remove => ("-", theme::error(), Some(theme::diff_del_emph_bg())),
        DiffLineKind::Context => (" ", theme::text_dim(), None),
        DiffLineKind::Ellipsis => unreachable!(),
    };
    let old_num = gutter_number(line.old_line);
    let new_num = gutter_number(line.new_line);
    let text = line.text.trim_end_matches(['\r', '\n']);
    let mut spans = vec![
        Span::raw(format!("  {old_num} {new_num} ")).fg(theme::text_muted()),
        Span::raw(marker).fg(fg).bold(),
    ];
    spans.extend(edited_spans(text, &line.edits, fg, emph_bg));
    Line::from(spans)
}

/// The row text split at the partial-edit ranges: edited runs carry the
/// kind's emphasis background while the rest of the row keeps the row
/// background painted behind it. Rows without edits render as one span.
fn edited_spans(
    text: &str,
    edits: &[(u32, u32)],
    fg: Color,
    emph_bg: Option<Color>,
) -> Vec<Span<'static>> {
    if edits.is_empty() {
        return vec![Span::raw(text.to_string()).fg(fg)];
    }
    let mut spans = Vec::new();
    let mut cursor = 0usize;
    for &(start, end) in edits {
        let start = floor_char_boundary(text, start as usize).max(cursor);
        let end = ceil_char_boundary(text, end as usize);
        if start > cursor {
            spans.push(Span::raw(text[cursor..start].to_string()).fg(fg));
        }
        if end > start {
            let mut run = Span::raw(text[start..end].to_string()).fg(fg);
            if let Some(bg) = emph_bg {
                run = run.bg(bg);
            }
            spans.push(run);
        }
        cursor = cursor.max(end);
    }
    if cursor < text.len() {
        spans.push(Span::raw(text[cursor..].to_string()).fg(fg));
    }
    spans
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut i = index.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut i = index.min(text.len());
    while i < text.len() && !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn gutter_number(value: Option<u64>) -> String {
    value
        .map(|n| format!("{n:>4}"))
        .unwrap_or_else(|| "    ".to_string())
}

/// The line-number gutter for a [`BodySource::Code`] row, matching the one
/// [`BodySource::Numbered`] paints so the two listings line up. Rows past
/// `numbered` (a trailing hint) get the same width, blank.
fn code_gutter(index: u32, numbered: usize) -> String {
    if (index as usize) < numbered {
        format!("    {:>4} ", index + 1)
    } else {
        "         ".to_string()
    }
}

/// A highlighted row's text without its gutter — what wrap counting measures
/// and what a copy puts on the clipboard.
fn code_text(line: &Line<'static>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// One chunk of a segment body. Fixed chunks keep their lines resident (they
/// are small: headers, labels, collapsed previews); sliced chunks project
/// their rows from a shared source and materialize only the rows intersecting
/// the viewport at paint time.
#[derive(Clone)]
pub enum BodyChunk {
    Fixed(FixedChunk),
    Sliced(SlicedChunk),
}

#[derive(Clone)]
pub struct FixedChunk {
    pub lines: Vec<Line<'static>>,
    counts: RefCell<Option<(u16, Rc<[u32]>)>>,
}

#[derive(Clone)]
pub struct SlicedChunk {
    pub source: BodySource,
    /// Index of the chunk's first source row within the projection.
    pub start: u32,
    /// The width the counts were built at: the width the segment owning the
    /// chunk is measured and painted at. Consuming them at any other width
    /// would slice the wrong source rows, so a mismatch is asserted in debug
    /// builds.
    width: u16,
    /// Wrapped-row count per source row at the build width. The chunk covers
    /// `[start..start + counts.len())` — below the source's full row range when
    /// the chunk's display range is trimmed (e.g. markdown trailing blank
    /// lines).
    counts: Rc<[u32]>,
}

impl BodyChunk {
    /// Chunk a run of source rows: runs at or under [`CHUNK_ROWS`] render
    /// fully materialized, longer runs render sliced. Diff runs always
    /// render sliced: their rows tint their full row per kind, which the
    /// painter resolves from the source at paint time.
    pub fn rows(source: BodySource, start: u32, width: u16, trim: bool) -> Self {
        let end = source.row_count();
        if end.saturating_sub(start) <= CHUNK_ROWS && !matches!(source, BodySource::Diff { .. }) {
            let lines = (start..end).map(|i| source.row(i)).collect();
            BodyChunk::Fixed(FixedChunk {
                lines,
                counts: RefCell::new(None),
            })
        } else {
            let counts: Rc<[u32]> = (start..end)
                .map(|i| source_row_count(&source, i, width, trim))
                .collect();
            BodyChunk::Sliced(SlicedChunk {
                source,
                start,
                width,
                counts,
            })
        }
    }

    /// A sliced chunk over `counts`-precomputed rows of `source`, covering
    /// `[start..start + counts.len())` at `width`: the width the counts were
    /// built with, which the owning segment must be measured and painted at.
    /// The projection must have that many rows.
    pub fn counted(source: BodySource, start: u32, width: u16, counts: Rc<[u32]>) -> Self {
        debug_assert!(
            usize::try_from(source.row_count().saturating_sub(start)).unwrap_or(usize::MAX)
                >= counts.len(),
        );
        BodyChunk::Sliced(SlicedChunk {
            source,
            start,
            width,
            counts,
        })
    }

    pub fn fixed(lines: Vec<Line<'static>>) -> Self {
        BodyChunk::Fixed(FixedChunk {
            lines,
            counts: RefCell::new(None),
        })
    }

    /// Wrapped rows the chunk produces at `width`.
    fn row_count(&self, width: u16, trim: bool) -> u32 {
        match self {
            BodyChunk::Fixed(chunk) => chunk.counts(width, trim).iter().sum(),
            BodyChunk::Sliced(chunk) => {
                chunk.assert_width(width);
                chunk.counts.iter().sum()
            }
        }
    }

    /// Paint the wrapped rows `band` (chunk-local) at `rect`.
    fn paint_band(&self, band: Range<u32>, width: u16, trim: bool, rect: Rect, buf: &mut Buffer) {
        match self {
            BodyChunk::Fixed(chunk) => {
                let counts = chunk.counts(width, trim);
                if let Some((first, last, offset)) = count_window(&counts, band.start, band.end) {
                    render_window(chunk.lines[first..=last].to_vec(), offset, trim, rect, buf);
                }
            }
            BodyChunk::Sliced(chunk) => {
                chunk.assert_width(width);
                let window = count_window(&chunk.counts, band.start, band.end);
                paint_row_bgs(&chunk.counts, band, rect, buf, |i| {
                    source_row_bg(&chunk.source, chunk.start + i as u32)
                });
                if let Some((first, last, offset)) = window {
                    let lines = (first..=last)
                        .map(|i| chunk.source.row(chunk.start + i as u32))
                        .collect::<Vec<Line<'static>>>();
                    render_window(lines, offset, trim, rect, buf);
                }
            }
        }
    }
}

/// Wrapped-row count of one source row at `width`: 1 when the row fits, the
/// exact wrapped count otherwise.
fn source_row_count(source: &BodySource, index: u32, width: u16, trim: bool) -> u32 {
    let text = source.row_text(index);
    if UnicodeWidthStr::width(text.as_str()) <= usize::from(width) {
        return 1;
    }
    wrapped_line_count(&source.row(index), width, trim)
}

/// The full-row background a source row paints behind its glyphs: diff
/// Add/Remove rows tint their whole row; every other row keeps the segment
/// background.
fn source_row_bg(source: &BodySource, index: u32) -> Option<Color> {
    let BodySource::Diff { lines } = source else {
        return None;
    };
    match lines.get(index as usize)?.kind {
        DiffLineKind::Add => Some(theme::diff_add_bg()),
        DiffLineKind::Remove => Some(theme::diff_del_bg()),
        DiffLineKind::Context | DiffLineKind::Ellipsis => None,
    }
}

/// Paint each wrapped row of `band` with the background its source row
/// carries, across the full content width (wrapped continuations included).
/// Cells without an explicit background keep it, so text painted on top
/// shows the row tint between and past the glyphs.
fn paint_row_bgs(
    counts: &[u32],
    band: Range<u32>,
    rect: Rect,
    buf: &mut Buffer,
    source_bg: impl Fn(usize) -> Option<Color>,
) {
    let mut cum = 0u32;
    let mut index = 0usize;
    for row in band.start..band.end {
        while index < counts.len() && row >= cum + counts[index] {
            cum += counts[index];
            index += 1;
        }
        if index >= counts.len() {
            break;
        }
        let Some(bg) = source_bg(index) else {
            continue;
        };
        let y = rect.y + u16::try_from(row - band.start).unwrap_or(u16::MAX);
        for x in rect.x..rect.x.saturating_add(rect.width) {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_bg(bg);
            }
        }
    }
}

/// Render `lines` with word wrapping, skipping `offset` wrapped rows from the
/// top. Ratatui wraps each source line independently, so a slice beginning
/// mid-body reproduces exactly the rows the whole-body paragraph shows at
/// that offset.
fn render_window(lines: Vec<Line<'static>>, offset: u32, trim: bool, rect: Rect, buf: &mut Buffer) {
    if lines.is_empty() {
        return;
    }
    Paragraph::new(lines)
        .wrap(Wrap { trim })
        .scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0))
        .render(rect, buf);
}

/// Map a wrapped-row band `[lo..hi)` onto the source rows covering it:
/// `(first row index, last row index, offset within the first row)`.
fn count_window(counts: &[u32], lo: u32, hi: u32) -> Option<(usize, usize, u32)> {
    debug_assert!(lo < hi);
    let mut cum = 0u32;
    let mut first: Option<(usize, u32)> = None;
    for (i, count) in counts.iter().enumerate() {
        let next = cum + count;
        if first.is_none() && next > lo {
            first = Some((i, lo - cum));
        }
        if next >= hi {
            return first.map(|(first, offset)| (first, i, offset));
        }
        cum = next;
    }
    None
}

/// Wrapped-row count of one rendered line at `width` — exactly what the line
/// contributes inside a larger paragraph, since ratatui wraps each source
/// line independently. Lines that fit take the O(width) fast path.
pub(crate) fn wrapped_line_count(line: &Line<'_>, width: u16, trim: bool) -> u32 {
    if line.width() <= usize::from(width) {
        return 1;
    }
    Paragraph::new(vec![line.clone()])
        .wrap(Wrap { trim })
        .line_count(width) as u32
}

/// The text one wrapped row of `line` shows at `width`: rendered into a
/// scratch buffer with the same paragraph settings so copy output matches
/// the pixels exactly. The fast path returns the spans as-is when the line
/// fits.
pub(crate) fn visual_row_text(line: &Line<'_>, width: u16, trim: bool, index: u32) -> String {
    if index == 0 && line.width() <= usize::from(width) {
        return line.spans.iter().map(|s| s.content.clone()).collect();
    }
    let total = wrapped_line_count(line, width, trim);
    let offset = index.min(total.saturating_sub(1));
    let area = Rect::new(0, 0, width.max(1), 1);
    let mut buf = Buffer::empty(area);
    Paragraph::new(vec![line.clone()])
        .wrap(Wrap { trim })
        .scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0))
        .render(area, &mut buf);
    (0..area.width)
        .map(|x| buf[(x, 0)].symbol().to_string())
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// The substring of a rendered row between content columns `[from, to)`,
/// keeping any wide glyph straddling a boundary. `to` past the row's end
/// takes the rest of the row.
pub(crate) fn slice_visual(text: &str, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut x = 0usize;
    for c in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if x + w <= from {
            x += w;
            continue;
        }
        if x >= to {
            break;
        }
        out.push(c);
        x += w;
    }
    out
}

/// One rendered chunk of the chat: its body chunks, an optional full-width
/// block background, padding applied inside that background, and an optional
/// click hit target spanning the segment's rows. Block models project into
/// segments; the chat engine measures, stamps hit addresses, and paints the
/// visible window of them into the frame.
pub struct Segment {
    pub chunks: Vec<BodyChunk>,
    pub bg: Option<Color>,
    pub padding: (u16, u16),
    pub hit: Option<BlockAddr>,
    /// Row ranges (in the segment's body-row space) that address one image
    /// inside a media block: clicking one opens the media viewer at that
    /// image. Stamped into `HitRegion`s by the turn renderer like `hit`.
    pub media_hits: Vec<MediaHit>,
    pub trim: bool,
}

/// A media block's per-image hit rows: `slot` is the image's index among the
/// block's image slots (the media viewer's addressing).
#[derive(Debug, Clone)]
pub struct MediaHit {
    pub from: u32,
    pub to: u32,
    pub slot: u16,
}

impl Segment {
    pub fn plain(lines: Vec<Line<'static>>) -> Self {
        Self::materialized(lines, None, (0, 0), true)
    }

    pub fn materialized(
        lines: Vec<Line<'static>>,
        bg: Option<Color>,
        padding: (u16, u16),
        trim: bool,
    ) -> Self {
        Self::chunked(BodyChunk::fixed(lines), bg, padding, trim)
    }

    /// A segment around one prebuilt chunk (e.g. a cached markdown render).
    pub fn chunked(chunk: BodyChunk, bg: Option<Color>, padding: (u16, u16), trim: bool) -> Self {
        Self {
            chunks: vec![chunk],
            bg,
            padding,
            hit: None,
            media_hits: Vec::new(),
            trim,
        }
    }

    pub fn spacer() -> Self {
        Self::plain(vec![Line::from("")])
    }

    fn text_width(&self, content_width: u16) -> u16 {
        text_width(content_width, self.padding)
    }

    /// Wrapped rows the body produces at `width` (excludes padding).
    fn body_rows(&self, width: u16) -> u32 {
        self.chunks
            .iter()
            .map(|chunk| chunk.row_count(width, self.trim))
            .sum()
    }

    fn is_empty(&self, width: u16) -> bool {
        self.body_rows(width) == 0
    }

    /// Wrapped rows the chunk at `index` occupies at `content_width` — the
    /// turn renderer uses it to bound a segment part's own hit target (a tool
    /// header's title rows). `0` when the segment has no such chunk.
    pub fn chunk_rows(&self, index: usize, content_width: u16) -> u32 {
        let width = self.text_width(content_width);
        self.chunks
            .get(index)
            .map_or(0, |chunk| chunk.row_count(width, self.trim))
    }

    /// Every row materialized: resident lines plus sliced source rows. For
    /// tests and one-off text extraction only.
    #[cfg(test)]
    pub fn flattened(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for chunk in &self.chunks {
            match chunk {
                BodyChunk::Fixed(chunk) => lines.extend(chunk.lines.iter().cloned()),
                BodyChunk::Sliced(chunk) => {
                    lines.extend(chunk.rows().map(|i| chunk.source.row(i)));
                }
            }
        }
        lines
    }

    pub fn measure(&self, content_width: u16) -> u32 {
        let width = self.text_width(content_width);
        let lines = if self.is_empty(width) {
            usize::from(self.bg.is_some())
        } else {
            self.body_rows(width) as usize
        };
        (lines.saturating_add(2 * self.padding.1 as usize)) as u32
    }

    /// Paint the segment given its row range in content space (`top`..`top +
    /// h`), clipped to the viewport `[scroll_y, scroll_y + clip.height)`.
    /// Rows outside the clip are skipped; only the chunks and source rows
    /// intersecting the clip materialize. A segment whose top rows fall above
    /// the viewport scrolls its paragraph so the visible rows stay aligned
    /// with the measured layout.
    pub fn paint(
        &self,
        clip: Rect,
        scroll_y: u32,
        top: u32,
        h: u32,
        content_width: u16,
        buf: &mut Buffer,
    ) {
        if h == 0 || clip.height == 0 {
            return;
        }
        let viewport_bottom = scroll_y + u32::from(clip.height);
        let vis_top = top.max(scroll_y);
        let vis_bottom = (top + h).min(viewport_bottom);
        if vis_top >= vis_bottom {
            return;
        }
        if let Some(bg) = self.bg {
            for row in vis_top..vis_bottom {
                let y = clip.y + u16::try_from(row - scroll_y).unwrap_or(u16::MAX);
                for x in clip.x..clip.x.saturating_add(content_width) {
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_bg(bg);
                    }
                }
            }
        }
        let width = self.text_width(content_width);
        if self.is_empty(width) {
            return;
        }
        let pad_y = u32::from(self.padding.1.min((h.min(u32::from(u16::MAX)) as u16) / 2));
        let text_top = top + pad_y;
        let text_bottom = (top + h).saturating_sub(pad_y);
        let vt = text_top.max(vis_top);
        let vb = text_bottom.min(vis_bottom);
        if vt >= vb {
            return;
        }
        let lo = vt - text_top;
        let hi = vb - text_top;
        let mut cursor = 0u32;
        for chunk in &self.chunks {
            let rows = chunk.row_count(width, self.trim);
            if cursor >= hi {
                break;
            }
            if cursor + rows <= lo {
                cursor += rows;
                continue;
            }
            let a = lo.max(cursor) - cursor;
            let b = hi.min(cursor + rows) - cursor;
            let rect = Rect {
                x: clip.x.saturating_add(self.padding.0),
                y: clip.y + u16::try_from(text_top + cursor + a - scroll_y).unwrap_or(u16::MAX),
                width,
                height: u16::try_from(b - a).unwrap_or(u16::MAX),
            };
            chunk.paint_band(a..b, width, self.trim, rect, buf);
            cursor += rows;
        }
    }

    /// Resolve a segment-local wrapped row back to the source row it
    /// projects, mirroring `paint`'s layout. `None` on padding rows, empty
    /// segments, and rows past the body.
    pub fn locate_row(&self, row_in_seg: u32, content_width: u16) -> Option<ResolvedRow> {
        let width = self.text_width(content_width);
        if self.is_empty(width) {
            return None;
        }
        let pad_y = u32::from(self.padding.1);
        let body_row = row_in_seg.checked_sub(pad_y)?;
        let mut cursor = 0u32;
        for chunk in &self.chunks {
            let rows = chunk.row_count(width, self.trim);
            if body_row < cursor + rows {
                let local = body_row - cursor;
                return match chunk {
                    BodyChunk::Fixed(chunk) => {
                        let counts = chunk.counts(width, self.trim);
                        let (first, _last, offset) = count_window(&counts, local, local + 1)?;
                        let source = BodySource::Lines {
                            lines: Rc::from(chunk.lines.clone()),
                        };
                        Some(ResolvedRow {
                            source,
                            source_row: first as u32,
                            wrap_index: offset,
                            wrap_total: counts[first],
                            text_width: width,
                            pad_x: self.padding.0,
                            trim: self.trim,
                        })
                    }
                    BodyChunk::Sliced(chunk) => {
                        chunk.assert_width(width);
                        let (first, _last, offset) = count_window(&chunk.counts, local, local + 1)?;
                        Some(ResolvedRow {
                            source: chunk.source.clone(),
                            source_row: chunk.start + first as u32,
                            wrap_index: offset,
                            wrap_total: chunk.counts[first],
                            text_width: width,
                            pad_x: self.padding.0,
                            trim: self.trim,
                        })
                    }
                };
            }
            cursor += rows;
        }
        None
    }
}

/// A segment-local wrapped row resolved back to its source: which body row
/// produced it, which wrapped slice of that row it is, and the source handle
/// for text extraction. Copy-only; paint never touches it.
pub struct ResolvedRow {
    pub source: BodySource,
    pub source_row: u32,
    /// Wrapped-row offset within the source row.
    pub wrap_index: u32,
    pub wrap_total: u32,
    /// Text width the row was resolved at (content width minus the segment
    /// padding), for visual extraction.
    pub text_width: u16,
    /// Segment padding columns the text starts at, in content coordinates.
    pub pad_x: u16,
    pub trim: bool,
}

impl ResolvedRow {
    /// The row's logical copy text, without layout decoration.
    pub fn copy_text(&self) -> String {
        self.source.row_copy_text(self.source_row)
    }

    /// The styled line of the source row.
    pub fn line(&self) -> Line<'static> {
        self.source.row(self.source_row)
    }
}

impl SlicedChunk {
    /// The counts only describe rows wrapped at the chunk's own build width;
    /// the segment measuring and painting them has to sit at exactly that
    /// width.
    fn assert_width(&self, width: u16) {
        debug_assert_eq!(
            self.width, width,
            "chunk counts built at width {} but consumed at {width}",
            self.width
        );
    }

    /// The chunk's covered source-row range: `[start..start +
    /// counts.len())`.
    #[cfg(test)]
    pub fn rows(&self) -> Range<u32> {
        self.start..self.start + self.counts.len() as u32
    }
}

impl FixedChunk {
    /// Wrapped-row count per resident line at `width`, memoized per width.
    fn counts(&self, width: u16, trim: bool) -> Rc<[u32]> {
        let mut memo = self.counts.borrow_mut();
        if let Some((memo_width, counts)) = memo.as_ref()
            && *memo_width == width
        {
            return counts.clone();
        }
        let counts: Rc<[u32]> = self
            .lines
            .iter()
            .map(|line| wrapped_line_count(line, width, trim))
            .collect();
        *memo = Some((width, counts.clone()));
        counts
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn buffer_rows(buf: &Buffer, w: u16, h: u16) -> Vec<String> {
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn plain_segment_trims_leading_whitespace() {
        let seg = Segment::plain(vec![Line::from("    indented prose")]);
        let w = 20;
        assert!(seg.trim);
        let mut buf = Buffer::empty(Rect::new(0, 0, w, 1));
        seg.paint(buf.area, 0, 0, seg.measure(w), w, &mut buf);
        assert_eq!(buffer_rows(&buf, w, 1)[0], "indented prose");
    }

    #[test]
    fn untrimmed_segment_keeps_leading_whitespace_when_wrapping() {
        let long = "        let value = compute_something(with_a_long_argument, more_args);";
        let del = Line::from(vec![
            Span::raw("     3      "),
            Span::raw("-"),
            Span::raw(long.to_string()),
        ]);
        let seg = Segment {
            chunks: vec![BodyChunk::fixed(vec![del])],
            bg: None,
            padding: (0, 0),
            hit: None,
            media_hits: Vec::new(),
            trim: false,
        };
        let w = 44;
        let h = seg.measure(w);
        assert!(h >= 2, "row must wrap");
        let mut buf = Buffer::empty(Rect::new(0, 0, w, h as u16));
        seg.paint(buf.area, 0, 0, h, w, &mut buf);
        let rows = buffer_rows(&buf, w, h as u16);
        assert!(
            rows[0].starts_with("     3      -"),
            "gutter: {:?}",
            rows[0]
        );
        assert!(
            rows[0].contains("        let value"),
            "code indent: {:?}",
            rows[0]
        );
        assert!(
            rows[1..]
                .iter()
                .all(|r| r.is_empty() || r.starts_with(|c: char| !c.is_whitespace())),
            "continuation rows must not be dedented: {rows:?}"
        );
    }

    fn tricky_lines() -> Vec<Line<'static>> {
        vec![
            Line::from("short line"),
            Line::from(""),
            Line::from("a long word with no break opportunities aaaaaaaaaaaaaaaaaaaaaaaa end"),
            Line::from("日本語のテキストは幅が二倍になります so it wraps often"),
            Line::from("trailing spaces   "),
            Line::from("word word word word word word word word"),
            Line::from("exact-width-line-abcdefghij"),
        ]
    }

    #[test]
    fn per_line_counts_match_full_paragraph_count() {
        let lines = tricky_lines();
        for width in [10u16, 20, 27, 28, 40, 80] {
            for trim in [true, false] {
                let full = Paragraph::new(lines.clone())
                    .wrap(Wrap { trim })
                    .line_count(width) as u32;
                let sum: u32 = lines
                    .iter()
                    .map(|line| wrapped_line_count(line, width, trim))
                    .sum();
                assert_eq!(sum, full, "width {width} trim {trim}");
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn full_render(seg: &Segment, width: u16) -> Buffer {
        let h = seg.measure(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, h as u16));
        seg.paint(buf.area, 0, 0, h, width, &mut buf);
        buf
    }

    #[cfg(test)]
    pub(crate) fn assert_windows_match(seg: &Segment, width: u16, full: &Buffer, scrolls: &[u32]) {
        let height = full.area().height;
        for &scroll_y in scrolls {
            let viewport = height.min(6);
            let clip = Rect::new(0, 0, width, viewport);
            let mut buf = Buffer::empty(clip);
            seg.paint(clip, scroll_y, 0, u32::from(height), width, &mut buf);
            for row in 0..viewport as u32 {
                let content_row = scroll_y + row;
                if content_row >= height as u32 {
                    break;
                }
                for x in 0..width {
                    let expected = &full[(x, content_row as u16)];
                    let actual = &buf[(x, row as u16)];
                    assert_eq!(
                        actual.symbol(),
                        expected.symbol(),
                        "symbol row {content_row} col {x} scroll {scroll_y}"
                    );
                    assert_eq!(
                        actual.fg, expected.fg,
                        "fg row {content_row} col {x} scroll {scroll_y}"
                    );
                    assert_eq!(
                        actual.bg, expected.bg,
                        "bg row {content_row} col {x} scroll {scroll_y}"
                    );
                }
            }
        }
    }

    #[test]
    fn windowed_paint_matches_full_paint_for_fixed_chunks() {
        let seg = Segment::plain(tricky_lines());
        let width = 28;
        let full = full_render(&seg, width);
        assert_windows_match(
            &seg,
            width,
            &full,
            &[0, 1, 3, 5, 7, u32::from(full.area().height) - 1],
        );
    }

    fn big_text(count: u32) -> String {
        (0..count)
            .map(|i| {
                if i % 7 == 0 {
                    format!("out {i}: a long tail that surely wraps beyond the pane edge {i}")
                } else {
                    format!("out {i}: value {i} with some padding text to fill width")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn materialized_text_lines(count: u32) -> Vec<Line<'static>> {
        big_text(count)
            .lines()
            .map(|row| Line::from(Span::raw(row.to_string()).fg(theme::text_dim())))
            .collect()
    }

    fn sliced_text_segment(width: u16) -> Segment {
        let source = BodySource::Text {
            rows: TextRows::new(big_text(220)),
            prefix: "",
            style: Style::new().fg(theme::text_dim()),
        };
        Segment {
            chunks: vec![BodyChunk::rows(source, 0, width, false)],
            bg: None,
            padding: (0, 0),
            hit: None,
            media_hits: Vec::new(),
            trim: false,
        }
    }

    #[test]
    fn sliced_chunk_paints_identically_to_materialized() {
        let width = 40;
        let sliced = sliced_text_segment(width);
        let materialized = Segment {
            chunks: vec![BodyChunk::fixed(materialized_text_lines(220))],
            bg: None,
            padding: (0, 0),
            hit: None,
            media_hits: Vec::new(),
            trim: false,
        };
        assert_eq!(
            sliced.flattened().len(),
            materialized.flattened().len(),
            "row count mismatch"
        );
        assert_eq!(sliced.measure(width), materialized.measure(width));
        let full = full_render(&materialized, width);
        assert_windows_match(
            &sliced,
            width,
            &full,
            &[0, 7, 100, 200, u32::from(full.area().height) - 1],
        );
    }

    fn text_source(count: u32) -> BodySource {
        BodySource::Text {
            rows: TextRows::new(big_text(count)),
            prefix: "",
            style: Style::new().fg(theme::text_dim()),
        }
    }

    #[test]
    fn windowed_paint_matches_full_paint_across_chunk_boundaries() {
        let width = 30u16;
        let header = vec![Line::from("header"), Line::from("")];
        let seg = Segment {
            chunks: vec![
                BodyChunk::fixed(header.clone()),
                BodyChunk::rows(
                    text_source(220),
                    0,
                    width.saturating_sub(2 * BLOCK_PADDING.0),
                    false,
                ),
                BodyChunk::fixed(vec![Line::from("trailer")]),
            ],
            bg: Some(theme::success_bg()),
            padding: BLOCK_PADDING,
            hit: None,
            media_hits: Vec::new(),
            trim: false,
        };
        let mut flat = header.clone();
        flat.extend(
            big_text(220)
                .lines()
                .map(|row| Line::from(Span::raw(row.to_string()).fg(theme::text_dim()))),
        );
        flat.push(Line::from("trailer"));
        let fixed_equivalent = Segment {
            chunks: vec![BodyChunk::fixed(flat)],
            bg: Some(theme::success_bg()),
            padding: BLOCK_PADDING,
            hit: None,
            media_hits: Vec::new(),
            trim: false,
        };
        assert_eq!(seg.measure(width), fixed_equivalent.measure(width));
        let full = full_render(&fixed_equivalent, width);
        assert_windows_match(
            &seg,
            width,
            &full,
            &[
                0,
                2,
                9,
                50,
                100,
                150,
                200,
                230,
                u32::from(full.area().height) - 1,
            ],
        );
    }

    #[test]
    fn short_runs_stay_fixed() {
        let source = BodySource::Text {
            rows: TextRows::new("a\nb\nc"),
            prefix: "",
            style: Style::new(),
        };
        match BodyChunk::rows(source, 0, 40, false) {
            BodyChunk::Fixed(chunk) => assert_eq!(chunk.lines.len(), 3),
            BodyChunk::Sliced(_) => panic!("short run must stay materialized"),
        }
    }

    #[test]
    fn text_rows_offsets_match_str_lines() {
        for text in [
            "",
            "a",
            "a\n",
            "a\nb",
            "a\r\nb",
            "\n\n",
            "a\n\nb\n",
            "one\r\ntwo\r\nthree",
        ] {
            let rows = TextRows::new(text);
            let expected: Vec<&str> = text.lines().collect();
            assert_eq!(rows.row_count() as usize, expected.len(), "text {text:?}");
            for (i, want) in expected.iter().enumerate() {
                assert_eq!(rows.row_str(i as u32), *want, "text {text:?} row {i}");
            }
        }
    }

    #[test]
    fn empty_body_segment_measures_as_bg_row() {
        let seg = Segment {
            chunks: Vec::new(),
            bg: Some(theme::prompt_bg()),
            padding: BLOCK_PADDING,
            hit: None,
            media_hits: Vec::new(),
            trim: true,
        };
        assert_eq!(seg.measure(40), 1 + 2 * u32::from(BLOCK_PADDING.1));
    }

    fn sample_text_source() -> BodySource {
        BodySource::Text {
            rows: TextRows::new("short\na very long tool output row that wraps around the\nthird"),
            prefix: "",
            style: Style::new(),
        }
    }

    #[test]
    fn locate_row_resolves_fixed_chunks() {
        let seg = Segment::chunked(
            BodyChunk::rows(sample_text_source(), 0, 40, false),
            None,
            (2, 1),
            false,
        );
        assert_eq!(seg.measure(40), 6);
        assert!(seg.locate_row(0, 40).is_none(), "padding row");
        let head = seg.locate_row(1, 40).expect("first body row");
        assert_eq!(head.copy_text(), "short");
        assert_eq!((head.wrap_index, head.wrap_total), (0, 1));
        let wrapped_head = seg.locate_row(2, 40).expect("wrapped row");
        assert_eq!(wrapped_head.source_row, 1);
        assert_eq!(wrapped_head.wrap_index, 0);
        let wrapped_tail = seg.locate_row(3, 40).expect("wrapped tail");
        assert_eq!(wrapped_tail.source_row, 1);
        assert_eq!(wrapped_tail.wrap_index, 1);
        let tail = seg.locate_row(4, 40).expect("third source row");
        assert_eq!(tail.copy_text(), "third");
        assert!(seg.locate_row(5, 40).is_none(), "past the body");
    }

    #[test]
    fn locate_row_resolves_sliced_chunks() {
        // The counts are built at the padded segment's text width (40 content
        // columns minus the two columns of inset per side), the width the
        // segment is measured and painted at.
        let source = sample_text_source();
        let width = text_width(40, (2, 1));
        let counts: Rc<[u32]> = (0..3)
            .map(|i| source_row_count(&source, i, width, false))
            .collect();
        let seg = Segment::chunked(
            BodyChunk::counted(source, 0, width, counts),
            None,
            (2, 1),
            false,
        );
        let mid = seg.locate_row(3, 40).expect("second wrapped row");
        assert_eq!(mid.source_row, 1);
        assert_eq!(mid.wrap_index, 1);
        assert_eq!(mid.wrap_total, 2);
        let tail = seg.locate_row(4, 40).expect("third source row");
        assert_eq!(tail.copy_text(), "third");
        assert!(seg.locate_row(5, 40).is_none(), "trailing padding");
    }

    #[test]
    fn visual_row_text_matches_painted_window() {
        for (trim, line) in [
            (false, Line::from("short line")),
            (
                false,
                Line::from("a much longer line that will definitely wrap at the given width"),
            ),
            (
                false,
                Line::from("        let value = compute_something(with_a_long_argument, args);"),
            ),
            (
                true,
                Line::from("        let value = compute_something(with_a_long_argument, args);"),
            ),
        ] {
            let w = 30;
            let total = wrapped_line_count(&line, w, trim);
            let mut buf = Buffer::empty(Rect::new(
                0,
                0,
                w,
                u16::try_from(2 * total.max(1)).unwrap_or(u16::MAX),
            ));
            Paragraph::new(vec![line.clone()])
                .wrap(Wrap { trim })
                .render(buf.area, &mut buf);
            for i in 0..total {
                let painted: String = (0..w)
                    .map(|x| buf[(x, i as u16)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string();
                assert_eq!(visual_row_text(&line, w, trim, i), painted);
            }
        }
    }

    #[test]
    fn visual_row_text_fast_path_matches_spans() {
        let line = Line::from("no wrap here");
        assert_eq!(visual_row_text(&line, 40, true, 0), "no wrap here");
    }

    #[test]
    fn copy_text_strips_layout_decoration() {
        let numbered = BodySource::Numbered {
            rows: TextRows::new("let x = 1;\nlet y = 2;"),
        };
        assert_eq!(numbered.row_copy_text(0), "let x = 1;");
        assert_eq!(numbered.row_text(0), "       1 let x = 1;");
        let diff = BodySource::Diff {
            lines: Rc::from(vec![
                DiffLine {
                    kind: DiffLineKind::Add,
                    old_line: None,
                    new_line: Some(3),
                    text: "let z = 3;".to_string(),
                    edits: Vec::new(),
                },
                DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(3),
                    new_line: Some(3),
                    text: "kept".to_string(),
                    edits: Vec::new(),
                },
            ]),
        };
        assert_eq!(diff.row_copy_text(0), "+let z = 3;");
        assert_eq!(diff.row_copy_text(1), " kept");
    }

    /// A code row is the numbered listing's layout with the highlighting kept:
    /// the gutter is decoration (never copied), the spans are the code. Rows
    /// past `numbered` (a hint) keep the gutter's width but no number.
    #[test]
    fn code_rows_keep_their_spans_behind_a_gutter() {
        let code = BodySource::Code {
            lines: Rc::from(vec![
                Line::from(vec![
                    Span::raw("let").fg(shuvarie_highlight::theme::code_keyword()),
                    Span::raw(" x = 1;"),
                ]),
                Line::from("second"),
                Line::from("… +4 more lines"),
            ]),
            numbered: 2,
        };
        assert_eq!(code.row_count(), 3);
        assert_eq!(code.row_copy_text(0), "let x = 1;");
        assert_eq!(code.row_text(0), "       1 let x = 1;");
        // The copy text carries no gutter, and the painted row does.
        assert_eq!(code.row_copy_text(1), "second");
        let painted = code.row(1);
        assert_eq!(painted.spans[0].content.as_ref(), "       2 ");
        assert_eq!(painted.spans[1].content.as_ref(), "second");
        // An unnumbered row lines up with the code but claims no line number.
        assert_eq!(code.row_text(2), "         … +4 more lines");
        assert_eq!(code.row_copy_text(2), "… +4 more lines");
    }

    fn emphasis_diff_source() -> BodySource {
        BodySource::Diff {
            lines: Rc::from(vec![
                DiffLine {
                    kind: DiffLineKind::Remove,
                    old_line: Some(3),
                    new_line: None,
                    text: "let value = old();\n".to_string(),
                    edits: vec![(12, 15)],
                },
                DiffLine {
                    kind: DiffLineKind::Add,
                    old_line: None,
                    new_line: Some(3),
                    text: "let value = new();\n".to_string(),
                    edits: vec![(12, 15)],
                },
                DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(4),
                    new_line: Some(4),
                    text: "kept();\n".to_string(),
                    edits: Vec::new(),
                },
            ]),
        }
    }

    #[test]
    fn diff_rows_paint_row_background_with_partial_edit_emphasis() {
        let width = 40;
        let seg = Segment::chunked(
            BodyChunk::rows(emphasis_diff_source(), 0, width, false),
            Some(theme::success_bg()),
            (0, 0),
            false,
        );
        let buf = full_render(&seg, width);
        // Row layout: "  {old:>4} {new:>4} {marker}{text}" — the text starts
        // at column 13, so the emphasized run covers columns 25..28.
        let bg_at = |row: u32, x: u16| buf[(x, row as u16)].bg;
        assert_eq!(bg_at(0, 0), theme::diff_del_bg());
        assert_eq!(bg_at(0, 12), theme::diff_del_bg());
        assert_eq!(bg_at(0, width - 1), theme::diff_del_bg(), "full row");
        assert_eq!(bg_at(0, 25), theme::diff_del_emph_bg(), "run start");
        assert_eq!(bg_at(0, 27), theme::diff_del_emph_bg(), "run end");
        assert_eq!(bg_at(0, 28), theme::diff_del_bg(), "after the run");
        assert_eq!(bg_at(1, 0), theme::diff_add_bg());
        assert_eq!(bg_at(1, 25), theme::diff_add_emph_bg());
        assert_eq!(bg_at(1, 28), theme::diff_add_bg());
        assert_eq!(bg_at(2, 0), theme::success_bg(), "context row");
        assert_eq!(bg_at(2, width - 1), theme::success_bg());
    }

    #[test]
    fn diff_row_background_covers_wrapped_continuations() {
        let source = BodySource::Diff {
            lines: Rc::from(vec![DiffLine {
                kind: DiffLineKind::Remove,
                old_line: Some(1),
                new_line: None,
                text: "a long tool-edited row that certainly wraps past the pane edge for sure\n"
                    .to_string(),
                edits: Vec::new(),
            }]),
        };
        let width = 30;
        let seg = Segment::chunked(
            BodyChunk::rows(source, 0, width, false),
            Some(theme::surface()),
            (0, 0),
            false,
        );
        let buf = full_render(&seg, width);
        let rows = buffer_rows(&buf, width, buf.area().height);
        assert!(rows.iter().filter(|r| !r.is_empty()).count() >= 2, "wraps");
        for (y, row) in rows.iter().enumerate() {
            if row.is_empty() {
                continue;
            }
            for x in 0..width {
                assert_eq!(
                    buf[(x, y as u16)].bg,
                    theme::diff_del_bg(),
                    "row {y} col {x}"
                );
            }
        }
    }

    #[test]
    fn sliced_diff_rows_paint_backgrounds_like_the_full_render() {
        let lines: Vec<DiffLine> = (0..60)
            .map(|i| DiffLine {
                kind: if i % 2 == 0 {
                    DiffLineKind::Remove
                } else {
                    DiffLineKind::Add
                },
                old_line: (i % 2 == 0).then_some(i as u64),
                new_line: (i % 2 == 1).then_some(i as u64),
                text: format!(
                    "edited row {i} with enough words to fill the pane width several times over"
                ),
                edits: (i % 2 == 0).then_some((0u32, 6u32)).into_iter().collect(),
            })
            .collect();
        let width = 60;
        let seg = Segment::chunked(
            BodyChunk::rows(
                BodySource::Diff {
                    lines: Rc::from(lines),
                },
                0,
                width,
                false,
            ),
            Some(theme::success_bg()),
            (0, 0),
            false,
        );
        assert!(
            matches!(seg.chunks[0], BodyChunk::Sliced(_)),
            "60 rows must slice"
        );
        let full = full_render(&seg, width);
        assert_eq!(full[(0, 0)].bg, theme::diff_del_bg());
        // The rows overflow the pane and wrap, so locate the first Add row's
        // leading wrapped row instead of assuming its y.
        let add_row = buffer_rows(&full, width, full.area().height)
            .iter()
            .position(|row| row.contains("edited row 1"))
            .expect("add row rendered") as u16;
        assert_eq!(full[(0, add_row)].bg, theme::diff_add_bg());
        assert_windows_match(
            &seg,
            width,
            &full,
            &[0, 20, 61, u32::from(full.area().height) - 1],
        );
    }
}
