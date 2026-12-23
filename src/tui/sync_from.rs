//! The "sync from…" picker (Ctrl+O): which copy of a registry to sync.
//!
//! A registry has more than one copy of its catalog — the hosted service and
//! Selune's bundled catalog for the built-in registry, the configured `url` for
//! a custom one — and which to read is the user's call, so the shortcut opens
//! this list over the provider/model selector instead of toggling one source
//! blind. The pick lands back in the selector as a sync request.

use ratatui::layout::Constraint::{Length, Min};
use ratatui::prelude::*;
use ratatui::widgets::{List, ListItem, Paragraph};
use shuvarie_core::catalog::RegistrySource;
use termina::event::{KeyCode, KeyEvent};

use super::list::{render_list_item_line, scroll_offset_for};
use super::registry::SyncSource;
use super::{popup, theme};

/// Rows outside the list: the hint bar.
const FIXED_ROWS: u16 = 1;

/// The height of the source list painted into `area`.
pub fn list_height(area: Rect) -> Option<u16> {
    popup::list_height(area, false, (PERCENT_X, PERCENT_Y), FIXED_ROWS)
}

/// The picker's rect: half the page each way, whatever the row count (the
/// list scrolls).
const PERCENT_X: u16 = 50;
const PERCENT_Y: u16 = 50;

#[derive(Debug, PartialEq, Eq)]
pub enum SyncFromMessage {
    Next,
    Prev,
    Select,
    Close,
    Resize { viewport_height: u16 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum SyncFromEffect {
    /// Sync the chosen registry from the chosen copy.
    Sync {
        registry: String,
        source: RegistrySource,
    },
    Close,
}

/// The open picker and the copies it offers. The sources are snapshotted at
/// open: the list is what the user chose from, not what a registry event
/// rewrote underneath the popup.
pub struct SyncFromPicker {
    pub open: bool,
    sources: Vec<SyncSource>,
    pub selected: usize,
    pub offset: usize,
    viewport_height: u16,
}

impl SyncFromPicker {
    pub fn new() -> Self {
        Self {
            open: false,
            sources: Vec::new(),
            selected: 0,
            offset: 0,
            viewport_height: 0,
        }
    }

    /// Opens over the selector that asked, listing the copies to sync from.
    pub fn open(&mut self, sources: Vec<SyncSource>) {
        self.open = true;
        self.selected = 0;
        self.offset = 0;
        self.sources = sources;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.sources.clear();
        self.selected = 0;
        self.offset = 0;
    }

    /// The offered copies, in list order. (Tests read the list the picker was
    /// opened with.)
    #[cfg(test)]
    pub fn sources(&self) -> &[SyncSource] {
        &self.sources
    }

    /// The row the selection is on.
    pub fn selected_source(&self) -> Option<&SyncSource> {
        self.sources.get(self.selected)
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<SyncFromMessage> {
        if !self.open {
            return None;
        }
        match key.code {
            KeyCode::Escape => Some(SyncFromMessage::Close),
            KeyCode::Enter => Some(SyncFromMessage::Select),
            KeyCode::Down | KeyCode::Char('j') => Some(SyncFromMessage::Next),
            KeyCode::Up | KeyCode::Char('k') => Some(SyncFromMessage::Prev),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: SyncFromMessage) -> Option<SyncFromEffect> {
        if !self.open {
            return None;
        }
        match msg {
            SyncFromMessage::Close => {
                self.close();
                Some(SyncFromEffect::Close)
            }
            SyncFromMessage::Select => {
                // Nothing to pick keeps the popup up rather than closing on a
                // stray Enter.
                let chosen = self.selected_source()?.clone();
                self.close();
                Some(SyncFromEffect::Sync {
                    registry: chosen.registry,
                    source: chosen.source,
                })
            }
            SyncFromMessage::Next => {
                if self.selected + 1 < self.sources.len() {
                    self.selected += 1;
                    self.recompute_offset();
                }
                None
            }
            SyncFromMessage::Prev => {
                self.selected = self.selected.saturating_sub(1);
                self.recompute_offset();
                None
            }
            SyncFromMessage::Resize { viewport_height } => {
                if self.viewport_height != viewport_height {
                    self.viewport_height = viewport_height;
                    self.recompute_offset();
                }
                None
            }
        }
    }

    fn recompute_offset(&mut self) {
        let vh = self.viewport_height as usize;
        self.offset = scroll_offset_for(self.selected, self.offset, vh, self.sources.len());
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect, dimmed: bool) {
        if !self.open {
            return;
        }
        let rect = popup::dialog_rect(area, false, PERCENT_X, PERCENT_Y);
        if rect.width < 2 || rect.height < 2 {
            return;
        }
        popup::dialog(frame, rect, "Sync from…", dimmed, |inner, buf| {
            let [list_area, hint_area] = Layout::vertical([Min(0), Length(1)]).areas(inner);
            let offset = scroll_offset_for(
                self.selected,
                self.offset,
                list_area.height as usize,
                self.sources.len(),
            );
            let visible_len = list_area.height as usize;
            let items: Vec<ListItem> = self.sources
                [offset..self.sources.len().min(offset + visible_len)]
                .iter()
                .enumerate()
                .map(|(row, source)| {
                    let mut line = vec![Span::raw(source.label.clone()).fg(theme::text())];
                    if !source.detail.is_empty() {
                        line.push(
                            Span::raw(format!("  {}", source.detail)).fg(theme::text_muted()),
                        );
                    }
                    render_list_item_line(Line::from(line), offset + row == self.selected)
                })
                .collect();
            Widget::render(List::new(items), list_area, buf);

            Paragraph::new(theme::help_line(&[
                ("↑↓", "navigate"),
                ("Enter", "sync"),
                ("Esc", "cancel"),
            ]))
            .fg(theme::text_muted())
            .render(hint_area, buf);
        });
    }
}

impl Default for SyncFromPicker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termina::event::Modifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::NONE)
    }

    fn source(registry: &str, source: RegistrySource) -> SyncSource {
        SyncSource {
            registry: registry.to_string(),
            source,
            label: format!("{registry} · {source:?}"),
            detail: String::new(),
        }
    }

    fn picker() -> SyncFromPicker {
        let mut picker = SyncFromPicker::new();
        picker.open(vec![
            source("selune", RegistrySource::Online),
            source("selune", RegistrySource::Builtin),
            source("acme", RegistrySource::Online),
        ]);
        picker
    }

    #[test]
    fn enter_hands_back_the_selected_copy() {
        let mut picker = picker();
        picker.update(SyncFromMessage::Next);
        let effect = picker.update(SyncFromMessage::Select).expect("a pick");
        assert_eq!(
            effect,
            SyncFromEffect::Sync {
                registry: "selune".to_string(),
                source: RegistrySource::Builtin,
            }
        );
        assert!(!picker.open, "the pick closes the popup");
        assert!(picker.sources().is_empty());
    }

    #[test]
    fn escape_closes_without_syncing() {
        let mut picker = picker();
        let mapped = picker.map_event(&key(KeyCode::Escape));
        assert_eq!(mapped, Some(SyncFromMessage::Close));
        assert_eq!(picker.update(mapped.unwrap()), Some(SyncFromEffect::Close));
        assert!(!picker.open);
    }

    #[test]
    fn movement_stays_within_the_offered_copies() {
        let mut picker = picker();
        picker.update(SyncFromMessage::Prev);
        assert_eq!(picker.selected, 0, "the first row is the top");
        for _ in 0..5 {
            picker.update(SyncFromMessage::Next);
        }
        assert_eq!(picker.selected, 2, "the last row is the bottom");
        assert_eq!(
            picker.selected_source().map(|s| s.registry.as_str()),
            Some("acme")
        );
    }

    #[test]
    fn j_and_k_navigate() {
        let picker = picker();
        assert_eq!(
            picker.map_event(&key(KeyCode::Char('j'))),
            Some(SyncFromMessage::Next)
        );
        assert_eq!(
            picker.map_event(&key(KeyCode::Char('k'))),
            Some(SyncFromMessage::Prev)
        );
    }

    #[test]
    fn a_closed_picker_maps_no_keys() {
        let picker = SyncFromPicker::new();
        assert_eq!(picker.map_event(&key(KeyCode::Enter)), None);
        assert_eq!(picker.selected_source(), None);
    }

    #[test]
    fn the_viewport_scrolls_the_selected_row_into_view() {
        let mut picker = SyncFromPicker::new();
        picker.open(
            (0..10)
                .map(|i| source(&format!("r{i}"), RegistrySource::Online))
                .collect(),
        );
        picker.update(SyncFromMessage::Resize { viewport_height: 3 });
        for _ in 0..9 {
            picker.update(SyncFromMessage::Next);
        }
        assert_eq!(picker.selected, 9);
        assert_eq!(
            picker.offset, 7,
            "the last row sits at the bottom of a three-row viewport"
        );
    }
}
