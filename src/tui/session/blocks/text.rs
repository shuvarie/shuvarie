use ratatui::prelude::*;

use super::super::md_cache::MdCache;
use super::super::segment::{BLOCK_PADDING, BodyChunk, Segment, TEXT_PADDING, text_width};
use super::super::virtualizer::TurnEst;
use crate::tui::theme;

/// Estimated row counters for a cached-markdown block: exact rendered line
/// counts once a view has rendered the content, the raw text line scan
/// before it.
fn est_for(cache: &MdCache, padding_rows: u32, deco_rows: u32) -> TurnEst {
    let mut est = TurnEst {
        padding_rows,
        deco_rows,
        ..TurnEst::default()
    };
    match cache.est_counters() {
        Some((lines, width)) => {
            est.text_lines = lines;
            est.text_width = width;
        }
        None => est.add_text(cache.content()),
    }
    est
}

/// The user's submitted message, rendered as a full-width warm block without
/// a header. The block padding provides the blank rows and the side inset.
pub struct UserPrompt {
    cache: MdCache,
}

impl UserPrompt {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            cache: MdCache::new(content),
        }
    }

    pub fn view(&self, width: u16) -> Vec<Segment> {
        let Some(chunks) = self.cache.chunks(text_width(width, BLOCK_PADDING)) else {
            return Vec::new();
        };
        vec![Segment {
            chunks,
            bg: Some(theme::prompt_bg()),
            padding: BLOCK_PADDING,
            hit: None,
            media_hits: Vec::new(),
            trim: true,
        }]
    }

    pub(super) fn est(&self) -> TurnEst {
        est_for(&self.cache, 2 * u32::from(BLOCK_PADDING.1), 0)
    }
}

/// A queued (steered) user prompt: shown in the chat while the agent works,
/// to be sent as the next user turn once the agent finishes its current
/// action (a tool call, a thinking segment, or a text segment). Renders like
/// a user prompt with a muted queue header.
pub struct SteeredPrompt {
    cache: MdCache,
}

impl SteeredPrompt {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            cache: MdCache::new(content),
        }
    }

    pub fn view(&self, width: u16) -> Vec<Segment> {
        if self.cache.content().is_empty() {
            return Vec::new();
        }
        let mut chunks = vec![BodyChunk::fixed(vec![Line::from(
            Span::raw("↻ steered — sends after the current action")
                .fg(theme::accent())
                .italic(),
        )])];
        chunks.extend(
            self.cache
                .chunks(text_width(width, BLOCK_PADDING))
                .unwrap_or_default(),
        );
        vec![Segment {
            chunks,
            bg: Some(theme::prompt_bg()),
            padding: BLOCK_PADDING,
            hit: None,
            media_hits: Vec::new(),
            trim: true,
        }]
    }

    pub(super) fn est(&self) -> TurnEst {
        est_for(&self.cache, 2 * u32::from(BLOCK_PADDING.1), 1)
    }
}

/// A chunk of assistant markdown. Text streams into the trailing chunk of the
/// in-flight turn; a tool call splits the stream into separate chunks.
/// Appends cost O(1); the render catches up on the next view by re-rendering
/// only the open region after the last safe markdown boundary.
pub struct TextBlock {
    cache: MdCache,
}

impl TextBlock {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            cache: MdCache::new(content),
        }
    }

    pub fn update(&mut self, msg: TextMessage) -> bool {
        match msg {
            TextMessage::Append(chunk) => {
                self.cache.append(&chunk);
                true
            }
        }
    }

    pub fn view(&self, width: u16) -> Vec<Segment> {
        let Some(chunks) = self.cache.chunks(width) else {
            return Vec::new();
        };
        vec![Segment {
            chunks,
            bg: None,
            padding: TEXT_PADDING,
            hit: None,
            media_hits: Vec::new(),
            trim: true,
        }]
    }

    pub(super) fn est(&self) -> TurnEst {
        est_for(&self.cache, 2 * u32::from(TEXT_PADDING.1), 0)
    }
}

pub enum TextMessage {
    Append(String),
}

/// A system message with its plain header line.
pub struct SystemText {
    cache: MdCache,
}

impl SystemText {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            cache: MdCache::new(content),
        }
    }

    pub fn view(&self, width: u16) -> Vec<Segment> {
        let mut chunks = vec![BodyChunk::fixed(vec![Line::from(
            Span::raw("System").fg(theme::text_muted()).bold(),
        )])];
        chunks.extend(self.cache.chunks(width).unwrap_or_default());
        vec![Segment {
            chunks,
            bg: None,
            padding: (0, 0),
            hit: None,
            media_hits: Vec::new(),
            trim: true,
        }]
    }

    pub(super) fn est(&self) -> TurnEst {
        est_for(&self.cache, 0, 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuvarie_highlight::render;

    fn row_strings(seg: &Segment, width: u16) -> Vec<String> {
        let h = seg.measure(width);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, h as u16));
        seg.paint(buf.area, 0, 0, h, width, &mut buf);
        (0..h)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y as u16)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn text_block_pads_one_row_above_and_below() {
        let block = TextBlock::new("hello world");
        let seg = &block.view(40)[0];
        assert_eq!(seg.padding, (0, 1));
        assert_eq!(seg.bg, None);
        assert_eq!(seg.measure(40), 3);
        let est = block.est();
        assert_eq!(est.padding_rows, 2);
        assert_eq!(est.height(40), seg.measure(40));

        let rows = row_strings(seg, 40);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], "");
        assert_eq!(rows[1], "hello world");
        assert_eq!(rows[2], "");
    }

    #[test]
    fn reloaded_text_keeps_paragraph_breaks() {
        let block = TextBlock::new("First paragraph.\n\nSecond paragraph.");
        let seg = &block.view(60)[0];
        let rows = row_strings(seg, 60);
        assert_eq!(
            rows,
            vec!["", "First paragraph.", "", "Second paragraph.", ""]
        );
    }

    #[test]
    fn streamed_text_matches_one_shot_render() {
        let content = "## Title\n\nIntro paragraph.\n\n- a bullet\n- another\n\n```rust\nlet x = 1;\n```\n\nTail";
        let mut block = TextBlock::new("");
        let mut last = 0usize;
        for (i, _) in content.char_indices().skip(1) {
            block.update(TextMessage::Append(content[last..i].to_string()));
            last = i;
            let _ = block.view(60);
        }
        block.update(TextMessage::Append(content[last..].to_string()));
        let streamed = row_strings(&block.view(60)[0], 60);
        let one_shot =
            Segment::chunked(BodyChunk::fixed(render(content)), None, TEXT_PADDING, true);
        assert_eq!(streamed, row_strings(&one_shot, 60));
    }

    #[test]
    fn mid_heading_frame_does_not_split_title() {
        let mut block = TextBlock::new("");
        block.update(TextMessage::Append("Intro\n\n# Ti".into()));
        let frozen = row_strings(&block.view(60)[0], 60);
        block.update(TextMessage::Append("tle\n\nNext".into()));
        let streamed = row_strings(&block.view(60)[0], 60);
        let expected = Segment::chunked(
            BodyChunk::fixed(render("Intro\n\n# Title\n\nNext")),
            None,
            TEXT_PADDING,
            true,
        );
        assert_eq!(
            frozen,
            row_strings(
                &Segment::chunked(
                    BodyChunk::fixed(render("Intro\n\n# Ti")),
                    None,
                    TEXT_PADDING,
                    true
                ),
                60
            )
        );
        assert_eq!(streamed, row_strings(&expected, 60));
    }

    #[test]
    fn big_streamed_text_renders_sliced() {
        let content = (0..300)
            .map(|i| format!("paragraph line {i} with enough filler to wrap around the edge"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let block = TextBlock::new(&content);
        let seg = &block.view(60)[0];
        assert!(
            seg.chunks
                .iter()
                .any(|chunk| matches!(chunk, BodyChunk::Sliced(_))),
            "long committed runs must render sliced"
        );
        let materialized =
            Segment::chunked(BodyChunk::fixed(render(&content)), None, TEXT_PADDING, true);
        assert_eq!(seg.measure(60), materialized.measure(60));
        let full = crate::tui::session::segment::tests::full_render(&materialized, 60);
        crate::tui::session::segment::tests::assert_windows_match(
            seg,
            60,
            &full,
            &[0, 40, 200, u32::from(full.area().height) - 1],
        );
    }

    /// A prompt block's cached markdown counts must wrap at the block's inset
    /// text width, not at the outer content width: a table wider than the inset
    /// reserves too few rows otherwise, so its tail never reaches the frame and
    /// the following text lands mid-table. The cached render has to match a
    /// one-shot materialization of the same content at the same width.
    #[test]
    fn user_prompt_wraps_counts_at_its_inset_text_width() {
        let content =
            "| aaaaaa | bbbbbb | cccccc | dddddd |\n|---|---|---|---|\n| 1 | 2 | 3 | 4 |\n\nafter";
        let prompt = UserPrompt::new(content);
        let materialized = Segment::materialized(
            render(content),
            Some(theme::prompt_bg()),
            BLOCK_PADDING,
            true,
        );
        // 37 content columns leaves 33 text columns: rows inside the 33..37
        // band wrap at one width but not the other, so a mismatch is visible.
        for width in [24u16, 33, 37, 40, 60] {
            let seg = &prompt.view(width)[0];
            assert_eq!(
                seg.measure(width),
                materialized.measure(width),
                "measured height at width {width}"
            );
            assert_eq!(
                row_strings(seg, width),
                row_strings(&materialized, width),
                "painted rows at width {width}"
            );
            // The steered prompt insets the same body behind its queue header
            // row, so it measures that one chunk taller.
            let steered = SteeredPrompt::new(content);
            let steered_seg = &steered.view(width)[0];
            assert_eq!(
                steered_seg.measure(width),
                seg.measure(width) + steered_seg.chunk_rows(0, width),
                "steered prompt height at width {width}"
            );
        }
    }

    #[test]
    fn user_prompt_render_matches_one_shot() {
        let prompt = UserPrompt::new("**bold** intro\n\nsecond para");
        let seg = &prompt.view(50)[0];
        assert_eq!(seg.bg, Some(theme::prompt_bg()));
        assert_eq!(seg.padding, BLOCK_PADDING);
        let materialized = Segment::materialized(
            render("**bold** intro\n\nsecond para"),
            Some(theme::prompt_bg()),
            BLOCK_PADDING,
            true,
        );
        assert_eq!(row_strings(seg, 50), row_strings(&materialized, 50));
    }
}

