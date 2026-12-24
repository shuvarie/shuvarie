use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::prelude::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, Widget};

use super::theme;

pub fn scroll_offset_for(
    selected: usize,
    old_offset: usize,
    viewport_height: usize,
    len: usize,
) -> usize {
    if len == 0 || viewport_height == 0 {
        return 0;
    }
    let selected = selected.min(len - 1);
    let max_offset = len.saturating_sub(viewport_height);
    if selected < old_offset {
        selected
    } else if selected >= old_offset + viewport_height {
        selected.saturating_sub(viewport_height - 1).min(max_offset)
    } else {
        old_offset.min(max_offset)
    }
}

/// Minimal scroll offset keeping a `[start, end)` row span — measured in
/// rendered rows, so a row may cover several — inside a `viewport_height`-row
/// window of a `len`-row block, moving as little as possible from
/// `old_offset`. A row taller than the viewport is aligned to its top so its
/// first rows stay visible.
pub fn scroll_offset_for_row(
    start: usize,
    end: usize,
    old_offset: usize,
    viewport_height: usize,
    len: usize,
) -> usize {
    if len == 0 || viewport_height == 0 {
        return 0;
    }
    let max_offset = len.saturating_sub(viewport_height);
    let start = start.min(len - 1);
    let end = end.clamp(start + 1, len);
    if start < old_offset {
        start.min(max_offset)
    } else if end > old_offset + viewport_height {
        end.saturating_sub(viewport_height)
            .min(start)
            .min(max_offset)
    } else {
        old_offset.min(max_offset)
    }
}

/// Paints the visible window of a selectable list into `area`: the rows
/// `[offset, offset + area.height)` of `entries`, with `offset` clamped so the
/// selected row stays in view. `row` builds one row's item, told whether the
/// row is the selected one. Returns the offset painted from, so a caller
/// painting the same list twice (or measuring it) agrees with the last frame.
pub fn render_window<T>(
    buf: &mut Buffer,
    area: Rect,
    entries: &[T],
    selected: usize,
    offset: usize,
    mut row: impl FnMut(&T, bool) -> ListItem<'static>,
) -> usize {
    let offset = scroll_offset_for(selected, offset, area.height as usize, entries.len());
    let items: Vec<ListItem> = entries
        .iter()
        .enumerate()
        .skip(offset)
        .take(area.height as usize)
        .map(|(idx, entry)| row(entry, idx == selected))
        .collect();
    Widget::render(List::new(items), area, buf);
    offset
}

pub fn render_list_item(content: String, is_selected: bool) -> ListItem<'static> {
    let prefix: &'static str = if is_selected { "▶ " } else { "  " };
    let line = Line::from(vec![
        Span::raw(prefix).fg(theme::accent()),
        Span::raw(content).fg(theme::text()),
    ]);
    let style = if is_selected {
        ratatui::style::Style::new()
            .bg(theme::accent_bg())
            .fg(theme::text())
    } else {
        ratatui::style::Style::new()
    };
    ListItem::new(line).style(style)
}

pub fn render_list_item_line(line: Line<'static>, is_selected: bool) -> ListItem<'static> {
    let prefix: &'static str = if is_selected { "▶ " } else { "  " };
    let mut spans = vec![Span::raw(prefix).fg(theme::accent())];
    spans.extend(line.spans);
    let style = if is_selected {
        ratatui::style::Style::new()
            .bg(theme::accent_bg())
            .fg(theme::text())
    } else {
        ratatui::style::Style::new()
    };
    ListItem::new(Line::from(spans)).style(style)
}

pub fn render_list_item_dim(content: String, is_selected: bool) -> ListItem<'static> {
    let prefix: &'static str = if is_selected { "▶ " } else { "  " };
    let line = Line::from(vec![
        Span::raw(prefix).fg(theme::text_muted()),
        Span::raw(content).fg(theme::text_dim()),
    ]);
    let style = if is_selected {
        ratatui::style::Style::new()
            .bg(theme::accent_bg())
            .fg(theme::text_dim())
    } else {
        ratatui::style::Style::new()
    };
    ListItem::new(line).style(style)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_no_scroll_when_visible() {
        assert_eq!(scroll_offset_for(2, 0, 5, 10), 0);
    }

    #[test]
    fn offset_scrolls_down_when_selection_below_view() {
        assert_eq!(scroll_offset_for(7, 0, 5, 10), 3);
    }

    #[test]
    fn offset_scrolls_up_when_selection_above_view() {
        assert_eq!(scroll_offset_for(1, 5, 5, 10), 1);
    }

    #[test]
    fn offset_unchanged_when_selection_in_view() {
        assert_eq!(scroll_offset_for(6, 5, 5, 10), 5);
    }

    #[test]
    fn offset_empty_list_is_zero() {
        assert_eq!(scroll_offset_for(0, 0, 5, 0), 0);
    }

    #[test]
    fn offset_zero_viewport_is_zero() {
        assert_eq!(scroll_offset_for(5, 0, 0, 10), 0);
    }

    #[test]
    fn offset_at_last_item() {
        assert_eq!(scroll_offset_for(9, 5, 5, 10), 5);
    }

    #[test]
    fn offset_clamps_to_max() {
        assert_eq!(scroll_offset_for(9, 0, 5, 10), 5);
    }

    #[test]
    fn offset_selection_above_old_offset_returns_selected() {
        assert_eq!(scroll_offset_for(0, 3, 5, 10), 0);
    }

    #[test]
    fn row_offset_keeps_a_row_inside_the_window() {
        assert_eq!(scroll_offset_for_row(2, 4, 0, 4, 10), 0);
    }

    #[test]
    fn row_offset_scrolls_a_row_below_the_window_into_view() {
        assert_eq!(scroll_offset_for_row(5, 6, 0, 4, 10), 2);
    }

    #[test]
    fn row_offset_scrolls_back_to_a_row_above_the_window() {
        assert_eq!(scroll_offset_for_row(1, 3, 5, 4, 10), 1);
    }

    #[test]
    fn row_offset_stops_at_the_last_row() {
        assert_eq!(scroll_offset_for_row(8, 10, 0, 4, 10), 6);
    }

    #[test]
    fn row_offset_top_aligns_a_row_taller_than_the_window() {
        assert_eq!(scroll_offset_for_row(3, 9, 0, 4, 10), 3);
    }

    #[test]
    fn row_offset_is_zero_for_an_empty_block_or_viewport() {
        assert_eq!(scroll_offset_for_row(0, 1, 2, 4, 0), 0);
        assert_eq!(scroll_offset_for_row(0, 1, 2, 0, 10), 0);
    }
}
