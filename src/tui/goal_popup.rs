//! The `/goal` popup: a read-only, scrollable view of the conversation's goals
//! (`/goal`).
//!
//! The board is a snapshot taken when the popup opens; the core owns the goals,
//! so the popup only walks them — `/goal` again refreshes the snapshot. The
//! active goal is selected at open so the current goal is what the dialog lands
//! on, and the earlier goals of the conversation follow with their status and
//! recorded evidence.

use ratatui::layout::Constraint::{Length, Min};
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;
use shuvarie_core::goal::{format_elapsed, now_ms};
use shuvarie_core::{Goal, GoalStatus};
use termina::event::{KeyCode, KeyEvent};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{popup, theme};
use crate::tui::list::scroll_offset_for_row;
use crate::tui::popup::centered_rect;
use crate::tui::utils::ctrl;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalMessage {
    Next,
    Prev,
    First,
    Last,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalEffect {
    Close,
}

/// One rendered row of the popup and the goal it belongs to.
struct Row {
    goal: usize,
    line: Line<'static>,
}

/// The `/goal` popup: each goal of the conversation with its status, its
/// objective, and the summary the agent recorded when it closed it.
pub struct GoalPopup {
    pub open: bool,
    goals: Vec<Goal>,
    selected: usize,
}

impl GoalPopup {
    pub fn new() -> Self {
        Self {
            open: false,
            goals: Vec::new(),
            selected: 0,
        }
    }

    /// Open on a snapshot of the conversation's goals, selecting the active
    /// one (or the newest goal) so the current goal is what the dialog lands
    /// on.
    pub fn open(&mut self, goals: Vec<Goal>) {
        self.open = true;
        self.goals = goals;
        self.selected = self
            .goals
            .iter()
            .rposition(|goal| goal.status.is_active())
            .unwrap_or(self.goals.len().saturating_sub(1));
    }

    pub fn close(&mut self) {
        self.open = false;
        self.goals.clear();
        self.selected = 0;
    }

    /// The selected goal's index.
    #[cfg(test)]
    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<GoalMessage> {
        if ctrl(key) {
            return match key.code {
                KeyCode::Char('n') => Some(GoalMessage::Next),
                KeyCode::Char('p') => Some(GoalMessage::Prev),
                _ => None,
            };
        }
        match key.code {
            KeyCode::Escape | KeyCode::Char('q') => Some(GoalMessage::Close),
            KeyCode::Down | KeyCode::Char('j') => Some(GoalMessage::Next),
            KeyCode::Up | KeyCode::Char('k') => Some(GoalMessage::Prev),
            KeyCode::Home | KeyCode::Char('g') => Some(GoalMessage::First),
            KeyCode::End | KeyCode::Char('G') => Some(GoalMessage::Last),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: GoalMessage) -> Option<GoalEffect> {
        if !self.open {
            return None;
        }
        match msg {
            GoalMessage::Close => {
                self.close();
                Some(GoalEffect::Close)
            }
            GoalMessage::Next => {
                if !self.goals.is_empty() {
                    self.selected = (self.selected + 1).min(self.goals.len() - 1);
                }
                None
            }
            GoalMessage::Prev => {
                self.selected = self.selected.saturating_sub(1);
                None
            }
            GoalMessage::First => {
                self.selected = 0;
                None
            }
            GoalMessage::Last => {
                self.selected = self.goals.len().saturating_sub(1);
                None
            }
        }
    }

    /// One row per rendered line of every goal: a header line (`#N Status`
    /// with the continuation count and elapsed time while active), the
    /// objective, and the recorded summary when there is one. `width` is the
    /// list's inner width, which the objective and summary are elided to.
    fn rows(&self, width: usize) -> Vec<Row> {
        let now = now_ms();
        let mut rows = Vec::new();
        for (index, goal) in self.goals.iter().enumerate() {
            let selected = index == self.selected;
            let prefix = if selected { "▶ " } else { "  " };
            let (marker, marker_color, status_color) = match goal.status {
                GoalStatus::Active => ("●", theme::accent(), theme::accent()),
                GoalStatus::Completed => ("✓", theme::success(), theme::success()),
                GoalStatus::Cancelled => ("×", theme::text_muted(), theme::text_dim()),
            };
            let mut header = vec![
                Span::raw(prefix).fg(theme::accent()),
                Span::raw(format!("{marker} ")).fg(marker_color),
                Span::raw(format!("#{} ", goal.id)).fg(theme::text_muted()),
                Span::raw(goal.status.as_str().to_string()).fg(status_color),
            ];
            if goal.status.is_active() {
                header.push(Span::raw(format!("  ×{}", goal.continuations)).fg(theme::text_dim()));
                header.push(
                    Span::raw(format!(" · {}", format_elapsed(now - goal.started_ms)))
                        .fg(theme::text_muted()),
                );
            }
            rows.push(Row {
                goal: index,
                line: Line::from(header),
            });
            // Two columns of indent under the header (`  ` marker column plus
            // breathing room), so the objective lines up under the status.
            let body_width = width.saturating_sub(6);
            rows.push(Row {
                goal: index,
                line: Line::from(vec![
                    Span::raw("     ").fg(theme::text_muted()),
                    Span::raw(elide(&goal.objective, body_width)).fg(theme::text()),
                ]),
            });
            if let Some(summary) = &goal.summary {
                rows.push(Row {
                    goal: index,
                    line: Line::from(vec![
                        Span::raw("     ").fg(theme::text_muted()),
                        Span::raw(elide(summary, body_width))
                            .fg(theme::text_muted())
                            .italic(),
                    ]),
                });
            }
        }
        rows
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect, dimmed: bool) {
        if !self.open {
            return;
        }
        let popup = centered_rect(70, 60, area);
        popup::dialog(frame, popup, "Goals", dimmed, |inner, buf| {
            if inner.width == 0 || inner.height == 0 {
                return;
            }

            let [list_area, _spacer, help_area] =
                Layout::vertical([Min(0), Length(1), Length(1)]).areas(inner);

            if self.goals.is_empty() {
                Paragraph::new("No goals in this conversation.")
                    .fg(theme::text_muted())
                    .render(list_area, buf);
            } else {
                let rows = self.rows(inner.width as usize);
                // The span of rendered rows the selected goal covers, so the
                // window scrolls to keep the whole selected goal in view.
                let start = rows
                    .iter()
                    .position(|row| row.goal == self.selected)
                    .unwrap_or(0);
                let end = rows
                    .iter()
                    .rposition(|row| row.goal == self.selected)
                    .map_or(start + 1, |last| last + 1);
                let offset =
                    scroll_offset_for_row(start, end, 0, list_area.height as usize, rows.len());
                let visible: Vec<Line<'static>> = rows
                    .into_iter()
                    .enumerate()
                    .skip(offset)
                    .take(list_area.height as usize)
                    .map(|(_, row)| {
                        if row.goal == self.selected {
                            row.line
                                .patch_style(Style::new().bg(theme::accent_bg()).fg(theme::text()))
                        } else {
                            row.line
                        }
                    })
                    .collect();
                Paragraph::new(visible).render(list_area, buf);
            }

            let hint = theme::help_line(&[("↑↓", "walk"), ("Esc", "close")]);
            Paragraph::new(hint)
                .fg(theme::text_muted())
                .render(help_area, buf);
        });
    }
}

impl Default for GoalPopup {
    fn default() -> Self {
        Self::new()
    }
}

/// `text` cut to `max_width` display columns with a trailing `…` when it had
/// to be shortened.
fn elide(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut width = 0usize;
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if width + cw >= max_width {
            break;
        }
        out.push(ch);
        width += cw;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use termina::event::Modifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::empty())
    }

    fn goal(id: u64, objective: &str, status: GoalStatus) -> Goal {
        Goal {
            id,
            objective: objective.into(),
            status,
            summary: None,
            continuations: 0,
            started_ms: now_ms(),
        }
    }

    fn draw(popup: &GoalPopup, w: u16, h: u16) -> ratatui::buffer::Buffer {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|frame| popup.view(frame, frame.area(), false))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn body(buf: &ratatui::buffer::Buffer) -> String {
        (0..buf.area().height)
            .map(|y| {
                (0..buf.area().width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn row_with(buf: &ratatui::buffer::Buffer, needle: &str) -> u16 {
        (0..buf.area().height)
            .find(|&y| {
                (0..buf.area().width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}: {}", body(buf)))
    }

    #[test]
    fn open_selects_the_active_goal() {
        let mut popup = GoalPopup::new();
        popup.open(vec![
            goal(1, "First", GoalStatus::Completed),
            goal(2, "Second", GoalStatus::Active),
        ]);
        assert!(popup.open);
        assert_eq!(popup.selected(), 1, "the current goal is selected");

        // Without an active goal the newest goal is selected.
        popup.open(vec![
            goal(1, "First", GoalStatus::Completed),
            goal(2, "Second", GoalStatus::Cancelled),
        ]);
        assert_eq!(popup.selected(), 1);
    }

    #[test]
    fn open_with_no_goals_selects_nothing_and_says_so() {
        let _guard = theme::lock_for_tests();
        let mut popup = GoalPopup::new();
        popup.open(Vec::new());
        assert_eq!(popup.selected(), 0);
        let buf = draw(&popup, 60, 16);
        row_with(&buf, "No goals in this conversation.");
        row_with(&buf, "Esc close");
        // Navigation on an empty list is a no-op.
        assert_eq!(popup.update(GoalMessage::Next), None);
        assert_eq!(popup.update(GoalMessage::Last), None);
        assert!(popup.open, "an empty popup stays open");
    }

    #[test]
    fn view_lists_every_goal_with_status_objective_and_summary() {
        let _guard = theme::lock_for_tests();
        let mut popup = GoalPopup::new();
        let mut done = goal(1, "Migrate the auth package", GoalStatus::Completed);
        done.summary = Some("cargo test passes".into());
        let mut active = goal(2, "Sweep the failing tests", GoalStatus::Active);
        active.continuations = 3;
        popup.open(vec![done, active]);

        let buf = draw(&popup, 70, 20);
        row_with(&buf, "#1 Completed");
        row_with(&buf, "Migrate the auth package");
        row_with(&buf, "cargo test passes");
        row_with(&buf, "#2 Active");
        row_with(&buf, "Sweep the failing tests");
        let active_row = row_with(&buf, "#2 Active");
        assert!(
            (0..buf.area().width)
                .map(|x| buf[(x, active_row)].symbol().to_string())
                .collect::<String>()
                .contains("×3"),
            "the active goal shows its continuation count: {}",
            body(&buf)
        );
    }

    #[test]
    fn view_marks_the_selected_goal_with_the_highlight_band() {
        let _guard = theme::lock_for_tests();
        let mut popup = GoalPopup::new();
        popup.open(vec![
            goal(1, "First", GoalStatus::Completed),
            goal(2, "Second", GoalStatus::Active),
        ]);
        let buf = draw(&popup, 70, 20);
        let row_text = |y: u16| -> String {
            (0..buf.area().width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect()
        };
        let find = |needle: &str| -> (u16, u16) {
            let y = row_with(&buf, needle);
            let x = row_text(y).find(needle).expect("needle on its row") as u16;
            (x, y)
        };

        // The selected goal's header carries the walk marker and the band.
        let (marker_x, header_y) = find("▶");
        assert_eq!(
            buf[(marker_x, header_y)].style().bg,
            Some(theme::accent_bg()),
            "the selected goal's header carries the highlight band"
        );
        // The whole selected goal is banded: its indented objective line too.
        let (objective_x, objective_y) = find("Second");
        assert_eq!(
            buf[(objective_x, objective_y)].style().bg,
            Some(theme::accent_bg()),
            "the objective under the selected header is banded"
        );
        assert_eq!(
            buf[(objective_x - 1, objective_y)].style().bg,
            Some(theme::accent_bg()),
            "the indentation inside the selected goal is banded too"
        );

        // The unselected goal above it keeps no marker and no band.
        let (first_x, first_y) = find("First");
        assert!(
            !row_text(first_y).contains('▶'),
            "no walk marker on the unselected goal: {}",
            row_text(first_y)
        );
        assert_ne!(
            buf[(first_x, first_y)].style().bg,
            Some(theme::accent_bg()),
            "the unselected goal is not banded"
        );
    }

    #[test]
    fn escape_closes_the_popup_and_drops_the_snapshot() {
        let mut popup = GoalPopup::new();
        popup.open(vec![goal(1, "x", GoalStatus::Active)]);
        assert_eq!(popup.update(GoalMessage::Close), Some(GoalEffect::Close));
        assert!(!popup.open);
        assert!(popup.goals.is_empty());
        assert_eq!(popup.update(GoalMessage::Close), None);
    }

    #[test]
    fn navigation_clamps_at_the_ends() {
        let mut popup = GoalPopup::new();
        popup.open(vec![
            goal(1, "a", GoalStatus::Cancelled),
            goal(2, "b", GoalStatus::Cancelled),
            goal(3, "c", GoalStatus::Cancelled),
        ]);
        popup.update(GoalMessage::First);
        popup.update(GoalMessage::Prev);
        assert_eq!(popup.selected(), 0);
        for _ in 0..5 {
            popup.update(GoalMessage::Next);
        }
        assert_eq!(popup.selected(), 2, "clamps at the last goal");
        popup.update(GoalMessage::Last);
        assert_eq!(popup.selected(), 2);
        popup.update(GoalMessage::First);
        assert_eq!(popup.selected(), 0);
    }

    #[test]
    fn closed_popup_ignores_messages() {
        let mut popup = GoalPopup::new();
        assert_eq!(popup.update(GoalMessage::Next), None);
        assert_eq!(popup.update(GoalMessage::Close), None);
    }

    #[test]
    fn map_event_routes_the_keys() {
        let popup = GoalPopup::new();
        assert_eq!(
            popup.map_event(&key(KeyCode::Down)),
            Some(GoalMessage::Next)
        );
        assert_eq!(
            popup.map_event(&key(KeyCode::Char('j'))),
            Some(GoalMessage::Next)
        );
        assert_eq!(popup.map_event(&key(KeyCode::Up)), Some(GoalMessage::Prev));
        assert_eq!(
            popup.map_event(&key(KeyCode::Home)),
            Some(GoalMessage::First)
        );
        assert_eq!(popup.map_event(&key(KeyCode::End)), Some(GoalMessage::Last));
        assert_eq!(
            popup.map_event(&key(KeyCode::Escape)),
            Some(GoalMessage::Close)
        );
        assert_eq!(
            popup.map_event(&key(KeyCode::Char('q'))),
            Some(GoalMessage::Close)
        );
        assert_eq!(popup.map_event(&key(KeyCode::Char('x'))), None);
        let ctrl_n = KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL);
        assert_eq!(popup.map_event(&ctrl_n), Some(GoalMessage::Next));
    }

    #[test]
    fn elide_cuts_long_text_with_an_ellipsis() {
        assert_eq!(elide("short", 10), "short");
        assert_eq!(elide("0123456789", 5), "0123…");
        assert_eq!(elide("anything", 0), "");
    }
}
