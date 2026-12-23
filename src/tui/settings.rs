//! The `/settings` overlay: a two-tab editor over the global and local config
//! layers.
//!
//! Edits are staged in the overlay (one draft map per tab) and written when the
//! user presses `Ctrl+S`; closing with `Esc` discards the draft. A value equal
//! to the setting's default is sent as a reset, so the core removes the field
//! from the target layer instead of writing an explicit default.
//!
//! The local tab writes the workspace's own config layer. It is read-only when
//! an explicit `--config` file replaces the chain or the workspace's `configs`
//! trust category is denied; the overlay explains why instead of attempting a
//! save.

use std::collections::HashMap;

use ratatui::layout::Constraint::{Length, Min};
use ratatui::prelude::*;
use ratatui::widgets::{List, ListItem, Paragraph, Wrap};
use termina::event::{KeyCode, KeyEvent};

use super::{popup, theme};
use crate::tui::list::{render_list_item_line, scroll_offset_for_row};
use crate::tui::utils::ctrl;
use crate::tui::utils::text::truncate_spans;

use shuvarie_core::{
    Config, SettingEdit, SettingId, SettingKind, SettingValue, SettingsScope, SettingsSnapshot,
};

/// The height of the settings list painted into `area`.
pub fn list_height(area: Rect) -> Option<u16> {
    popup::list_height(area, false, (POPUP_PERCENT_X, POPUP_PERCENT_Y), FIXED_ROWS)
}

/// Popup geometry, shared with `App`'s viewport mirror so scroll offsets track
/// the painted list height.
pub const POPUP_PERCENT_X: u16 = 78;
pub const POPUP_PERCENT_Y: u16 = 74;

/// Rows outside the list: tab bar, path line, note area (2), hint bar.
pub const FIXED_ROWS: u16 = 5;

pub enum SettingsMessage {
    Next,
    Prev,
    NextTab,
    PrevTab,
    Activate,
    Reset,
    Input(char),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    ClearLine,
    CommitEdit,
    CancelEdit,
    Save,
    Close,
    Resize { viewport_height: u16 },
}

pub enum SettingsEffect {
    Close,
    Save {
        scope: SettingsScope,
        edits: Vec<SettingEdit>,
    },
}

#[derive(Clone)]
struct TextEdit {
    id: SettingId,
    chars: Vec<char>,
    cursor: usize,
}

impl TextEdit {
    fn new(id: SettingId, initial: &str) -> Self {
        let chars: Vec<char> = initial.chars().collect();
        let cursor = chars.len();
        Self { id, chars, cursor }
    }

    fn text(&self) -> String {
        self.chars.iter().collect()
    }

    fn insert(&mut self, c: char) {
        self.chars.insert(self.cursor, c);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.chars.len());
    }

    fn home(&mut self) {
        self.cursor = 0;
    }

    fn end(&mut self) {
        self.cursor = self.chars.len();
    }

    fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    /// The buffer with a cursor marker inserted at the cursor.
    fn display(&self) -> String {
        let mut out: String = self.chars[..self.cursor].iter().collect();
        out.push('▏');
        out.extend(&self.chars[self.cursor..]);
        out
    }
}

enum Entry {
    Header(&'static str),
    Setting { id: SettingId, index: usize },
}

fn entries() -> Vec<Entry> {
    let mut out = Vec::new();
    let mut section = "";
    for (index, id) in SettingId::ALL.iter().enumerate() {
        let next = id.section();
        if next != section {
            section = next;
            out.push(Entry::Header(next));
        }
        out.push(Entry::Setting { id: *id, index });
    }
    out
}

pub struct SettingsEditor {
    pub open: bool,
    snapshot: Option<SettingsSnapshot>,
    scope: SettingsScope,
    selected: usize,
    offset: usize,
    viewport_height: usize,
    drafts_global: HashMap<SettingId, SettingValue>,
    drafts_local: HashMap<SettingId, SettingValue>,
    editing: Option<TextEdit>,
    error: Option<String>,
    /// The scope whose save is in flight, so the response clears that tab's
    /// drafts (and only that tab's).
    saving_scope: Option<SettingsScope>,
}

impl SettingsEditor {
    pub fn new() -> Self {
        Self {
            open: false,
            snapshot: None,
            scope: SettingsScope::Global,
            selected: 0,
            offset: 0,
            viewport_height: 0,
            drafts_global: HashMap::new(),
            drafts_local: HashMap::new(),
            editing: None,
            error: None,
            saving_scope: None,
        }
    }

    pub fn open(&mut self) {
        self.snapshot = None;
        self.scope = SettingsScope::Global;
        self.selected = 0;
        self.offset = 0;
        self.drafts_global.clear();
        self.drafts_local.clear();
        self.editing = None;
        self.error = None;
        self.saving_scope = None;
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.drafts_global.clear();
        self.drafts_local.clear();
        self.editing = None;
        self.error = None;
        self.saving_scope = None;
    }

    /// Installs a snapshot from the core. `saved` marks the reply to a save:
    /// the saved tab's drafts are dropped and the error cleared. A fresh load
    /// drops every draft.
    pub fn accept_snapshot(&mut self, snapshot: SettingsSnapshot, saved: bool) {
        self.snapshot = Some(snapshot);
        if saved {
            if let Some(scope) = self.saving_scope.take() {
                self.drafts_mut(scope).clear();
            }
            self.editing = None;
        } else {
            self.drafts_global.clear();
            self.drafts_local.clear();
            self.editing = None;
        }
        self.error = None;
        self.recompute_offset();
    }

    pub fn set_error(&mut self, error: impl Into<String>) {
        self.error = Some(error.into());
        self.saving_scope = None;
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<SettingsMessage> {
        if ctrl(key) {
            return match key.code {
                KeyCode::Char('s') | KeyCode::Char('S') if self.editing.is_none() => {
                    Some(SettingsMessage::Save)
                }
                KeyCode::Char('u') if self.editing.is_some() => Some(SettingsMessage::ClearLine),
                _ => None,
            };
        }
        if self.editing.is_some() {
            return match key.code {
                KeyCode::Escape => Some(SettingsMessage::CancelEdit),
                KeyCode::Enter => Some(SettingsMessage::CommitEdit),
                KeyCode::Backspace => Some(SettingsMessage::Backspace),
                KeyCode::Delete => Some(SettingsMessage::Delete),
                KeyCode::Left => Some(SettingsMessage::Left),
                KeyCode::Right => Some(SettingsMessage::Right),
                KeyCode::Home => Some(SettingsMessage::Home),
                KeyCode::End => Some(SettingsMessage::End),
                KeyCode::Char(c) => Some(SettingsMessage::Input(c)),
                _ => None,
            };
        }
        match key.code {
            KeyCode::Escape => Some(SettingsMessage::Close),
            KeyCode::Tab | KeyCode::Right => Some(SettingsMessage::NextTab),
            KeyCode::BackTab | KeyCode::Left => Some(SettingsMessage::PrevTab),
            KeyCode::Down | KeyCode::Char('j') => Some(SettingsMessage::Next),
            KeyCode::Up | KeyCode::Char('k') => Some(SettingsMessage::Prev),
            KeyCode::Enter | KeyCode::Char(' ') => Some(SettingsMessage::Activate),
            KeyCode::Char('r') | KeyCode::Delete => Some(SettingsMessage::Reset),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: SettingsMessage) -> Option<SettingsEffect> {
        if !self.open {
            return None;
        }
        match msg {
            SettingsMessage::Close => {
                self.close();
                Some(SettingsEffect::Close)
            }
            SettingsMessage::Next => {
                self.selected = (self.selected + 1).min(SettingId::ALL.len() - 1);
                self.recompute_offset();
                None
            }
            SettingsMessage::Prev => {
                self.selected = self.selected.saturating_sub(1);
                self.recompute_offset();
                None
            }
            SettingsMessage::NextTab => {
                if self.snapshot.is_some() {
                    self.switch_scope(true);
                }
                None
            }
            SettingsMessage::PrevTab => {
                if self.snapshot.is_some() {
                    self.switch_scope(false);
                }
                None
            }
            SettingsMessage::Activate => {
                self.activate();
                None
            }
            SettingsMessage::Reset => {
                if self.snapshot.is_some()
                    && let Some(id) = self.selected_id()
                {
                    self.stage(id, id.default_value());
                }
                None
            }
            SettingsMessage::Input(c) => {
                if let Some(edit) = &mut self.editing {
                    edit.insert(c);
                    self.error = None;
                }
                None
            }
            SettingsMessage::Backspace => {
                if let Some(edit) = &mut self.editing {
                    edit.backspace();
                    self.error = None;
                }
                None
            }
            SettingsMessage::Delete => {
                if let Some(edit) = &mut self.editing {
                    edit.delete();
                    self.error = None;
                }
                None
            }
            SettingsMessage::Left => {
                if let Some(edit) = &mut self.editing {
                    edit.left();
                }
                None
            }
            SettingsMessage::Right => {
                if let Some(edit) = &mut self.editing {
                    edit.right();
                }
                None
            }
            SettingsMessage::Home => {
                if let Some(edit) = &mut self.editing {
                    edit.home();
                }
                None
            }
            SettingsMessage::End => {
                if let Some(edit) = &mut self.editing {
                    edit.end();
                }
                None
            }
            SettingsMessage::ClearLine => {
                if let Some(edit) = &mut self.editing {
                    edit.clear();
                    self.error = None;
                }
                None
            }
            SettingsMessage::CommitEdit => {
                self.commit_edit();
                None
            }
            SettingsMessage::CancelEdit => {
                self.editing = None;
                self.error = None;
                None
            }
            SettingsMessage::Save => self.save(),
            SettingsMessage::Resize { viewport_height } => {
                self.viewport_height = usize::from(viewport_height);
                self.recompute_offset();
                None
            }
        }
    }

    fn switch_scope(&mut self, forward: bool) {
        let next = match (self.scope, forward) {
            (SettingsScope::Global, true) | (SettingsScope::Local, false) => SettingsScope::Local,
            _ => SettingsScope::Global,
        };
        if next != self.scope {
            self.scope = next;
            self.editing = None;
            self.error = None;
            self.offset = 0;
            self.recompute_offset();
        }
    }

    fn selected_id(&self) -> Option<SettingId> {
        SettingId::ALL.get(self.selected).copied()
    }

    fn drafts_for(&self, scope: SettingsScope) -> &HashMap<SettingId, SettingValue> {
        match scope {
            SettingsScope::Global => &self.drafts_global,
            SettingsScope::Local => &self.drafts_local,
        }
    }

    fn drafts_mut(&mut self, scope: SettingsScope) -> &mut HashMap<SettingId, SettingValue> {
        match scope {
            SettingsScope::Global => &mut self.drafts_global,
            SettingsScope::Local => &mut self.drafts_local,
        }
    }

    /// The value shown for `id` in the active tab. Local rows inherit the
    /// merged value when the local layer does not override the field.
    fn display_value(&self, id: SettingId) -> SettingValue {
        let Some(snapshot) = &self.snapshot else {
            return id.default_value();
        };
        if let Some(value) = self.drafts_for(self.scope).get(&id) {
            return value.clone();
        }
        match self.scope {
            SettingsScope::Global => id.get(&snapshot.global),
            SettingsScope::Local => {
                let layer = id.get(&snapshot.local);
                if layer != id.default_value() {
                    layer
                } else {
                    id.get(&snapshot.effective)
                }
            }
        }
    }

    fn layer_value(&self, id: SettingId) -> SettingValue {
        let Some(snapshot) = &self.snapshot else {
            return id.default_value();
        };
        match self.scope {
            SettingsScope::Global => id.get(&snapshot.global),
            SettingsScope::Local => id.get(&snapshot.local),
        }
    }

    fn inherited(&self, id: SettingId) -> bool {
        if self.scope != SettingsScope::Local || self.drafts_local.contains_key(&id) {
            return false;
        }
        let Some(snapshot) = &self.snapshot else {
            return false;
        };
        id.is_default(&snapshot.local) && !id.is_default(&snapshot.effective)
    }

    fn pending(&self, id: SettingId) -> bool {
        self.drafts_for(self.scope).contains_key(&id)
    }

    fn dirty_count(&self) -> usize {
        self.drafts_for(self.scope).len()
    }

    /// Stages `value` for the selected tab. A value matching the layer's own
    /// current value clears the draft instead of creating a no-op edit.
    fn stage(&mut self, id: SettingId, value: SettingValue) {
        let layer = self.layer_value(id);
        let scope = self.scope;
        let drafts = self.drafts_mut(scope);
        if value == layer {
            drafts.remove(&id);
        } else {
            drafts.insert(id, value);
        }
        self.error = None;
    }

    fn activate(&mut self) {
        let Some(id) = self.selected_id() else {
            return;
        };
        if self.snapshot.is_none() || self.editing.is_some() {
            return;
        }
        let current = self.display_value(id);
        match id.kind() {
            SettingKind::Bool => {
                let toggled = !matches!(current, SettingValue::Bool(true));
                self.stage(id, SettingValue::Bool(toggled));
            }
            SettingKind::Choice {
                choices,
                allow_unset,
            } => {
                let next = next_choice(choices, allow_unset, &current);
                self.stage(id, next);
            }
            SettingKind::Number { .. }
            | SettingKind::OptionalNumber { .. }
            | SettingKind::OptionalText
            | SettingKind::CellSize => {
                let initial = edit_text(&current);
                self.editing = Some(TextEdit::new(id, &initial));
                self.error = None;
            }
        }
    }

    fn commit_edit(&mut self) {
        let Some(edit) = self.editing.clone() else {
            return;
        };
        let raw = edit.text();
        let parsed = match edit.id.kind() {
            SettingKind::Number { .. } => raw
                .trim()
                .parse::<u64>()
                .map(SettingValue::Number)
                .map_err(|_| format!("`{}` expects a whole number", edit.id.label())),
            SettingKind::OptionalNumber { .. } => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    Ok(SettingValue::OptionalNumber(None))
                } else {
                    trimmed
                        .parse::<u64>()
                        .map(|n| SettingValue::OptionalNumber(Some(n)))
                        .map_err(|_| format!("`{}` expects a whole number", edit.id.label()))
                }
            }
            SettingKind::OptionalText => {
                let trimmed = raw.trim();
                Ok(SettingValue::OptionalText(
                    (!trimmed.is_empty()).then(|| trimmed.to_string()),
                ))
            }
            SettingKind::CellSize => parse_cell_size(raw.trim()).map(SettingValue::CellSize),
            SettingKind::Bool | SettingKind::Choice { .. } => {
                self.editing = None;
                return;
            }
        };
        let value = match parsed {
            Ok(value) => value,
            Err(message) => {
                self.error = Some(message);
                return;
            }
        };
        let mut scratch = Config::default();
        if let Err(error) = edit.id.set(&mut scratch, &value) {
            self.error = Some(error.to_string());
            return;
        }
        self.stage(edit.id, value);
        self.editing = None;
    }

    fn save(&mut self) -> Option<SettingsEffect> {
        let Some(snapshot) = &self.snapshot else {
            return None;
        };
        if self.editing.is_some() {
            return None;
        }
        if self.scope == SettingsScope::Local && !snapshot.local_writable {
            self.error = Some(
                snapshot
                    .local_readonly_reason
                    .clone()
                    .unwrap_or_else(|| "local settings are read-only".to_string()),
            );
            return None;
        }
        let drafts = self.drafts_for(self.scope);
        let edits: Vec<SettingEdit> = SettingId::ALL
            .iter()
            .filter_map(|id| {
                drafts.get(id).map(|value| SettingEdit {
                    id: *id,
                    value: if *value == id.default_value() {
                        None
                    } else {
                        Some(value.clone())
                    },
                })
            })
            .collect();
        if edits.is_empty() {
            return None;
        }
        let scope = self.scope;
        self.saving_scope = Some(scope);
        self.error = None;
        Some(SettingsEffect::Save { scope, edits })
    }

    fn recompute_offset(&mut self) {
        if self.viewport_height == 0 {
            return;
        }
        let entries = entries();
        let line = entries
            .iter()
            .position(
                |entry| matches!(entry, Entry::Setting { index, .. } if *index == self.selected),
            )
            .unwrap_or(0);
        self.offset = scroll_offset_for_row(
            line,
            line + 1,
            self.offset,
            self.viewport_height,
            entries.len(),
        );
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect, dimmed: bool) {
        if !self.open {
            return;
        }
        let popup_area = popup::centered_rect(POPUP_PERCENT_X, POPUP_PERCENT_Y, area);
        popup::dialog(frame, popup_area, "Settings", dimmed, |inner, buf| {
            let [tabs_area, path_area, list_area, note_area, hint_area] =
                Layout::vertical([Length(1), Length(1), Min(1), Length(2), Length(1)]).areas(inner);

            self.view_tabs(tabs_area, buf);
            self.view_path(path_area, buf);

            if self.snapshot.is_none() {
                let (text, color) = match &self.error {
                    Some(error) => (format!("Could not read settings: {error}"), theme::error()),
                    None => ("Reading config…".to_string(), theme::text_muted()),
                };
                Paragraph::new(text)
                    .fg(color)
                    .wrap(Wrap { trim: true })
                    .render(list_area, buf);
                Paragraph::new(theme::help_line(&[("Esc", "close")]))
                    .fg(theme::text_muted())
                    .render(hint_area, buf);
                return;
            }

            self.view_list(list_area, buf);
            self.view_note(note_area, buf);
            let hint = if self.editing.is_some() {
                theme::help_line(&[("Enter", "commit"), ("Esc", "cancel"), ("Ctrl+U", "clear")])
            } else {
                theme::help_line(&[
                    ("Enter", "change"),
                    ("r", "reset"),
                    ("Tab", "global/local"),
                    ("Ctrl+S", "save"),
                    ("Esc", "close"),
                ])
            };
            Paragraph::new(hint)
                .fg(theme::text_muted())
                .render(hint_area, buf);
        });
    }

    fn view_tabs(&self, area: Rect, buf: &mut Buffer) {
        let mut spans = vec![Span::raw(" ")];
        for (index, scope) in [SettingsScope::Global, SettingsScope::Local]
            .into_iter()
            .enumerate()
        {
            if index > 0 {
                spans.push(Span::raw("  ").fg(theme::text_muted()));
            }
            let label = format!(" {} ", scope.label());
            if self.scope == scope {
                spans.push(
                    Span::raw(label)
                        .fg(theme::text())
                        .bg(theme::accent_bg())
                        .bold(),
                );
            } else {
                spans.push(Span::raw(label).fg(theme::text_dim()));
            }
        }
        if self.dirty_count() > 0 {
            spans
                .push(Span::raw(format!("   {} unsaved", self.dirty_count())).fg(theme::warning()));
        }
        let line = truncate_spans(spans, area.width as usize);
        Paragraph::new(Line::from(line)).render(area, buf);
    }

    fn view_path(&self, area: Rect, buf: &mut Buffer) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let (path, warning) = match self.scope {
            SettingsScope::Global => (&snapshot.global_path, None),
            SettingsScope::Local => (
                &snapshot.local_path,
                (!snapshot.local_writable)
                    .then(|| snapshot.local_readonly_reason.clone())
                    .flatten(),
            ),
        };
        let mut spans = vec![
            Span::raw("  "),
            Span::raw(path.display().to_string()).fg(theme::text_muted()),
        ];
        if let Some(reason) = warning {
            spans.push(Span::raw("  · read-only: ").fg(theme::warning()));
            spans.push(Span::raw(reason).fg(theme::warning()));
        }
        let line = truncate_spans(spans, area.width as usize);
        Paragraph::new(Line::from(line)).render(area, buf);
    }

    fn view_list(&self, area: Rect, buf: &mut Buffer) {
        let entries = entries();
        let height = area.height as usize;
        let visible: Vec<ListItem> = entries
            .iter()
            .skip(self.offset)
            .take(height)
            .map(|entry| match entry {
                Entry::Header(name) => ListItem::new(Line::from(vec![
                    Span::raw("  "),
                    Span::raw(format!("── {name} ──"))
                        .fg(theme::text_dim())
                        .bold(),
                ])),
                Entry::Setting { id, index } => {
                    let line = self.render_row(*id);
                    render_list_item_line(line, *index == self.selected)
                }
            })
            .collect();
        Widget::render(List::new(visible), area, buf);
    }

    fn render_row(&self, id: SettingId) -> Line<'static> {
        let mut spans = vec![Span::raw(format!("{:<26} ", id.label())).fg(theme::text_dim())];
        let editing_here = self.editing.as_ref().is_some_and(|edit| edit.id == id);
        if editing_here {
            let edit = self.editing.as_ref().expect("checked above");
            spans.push(Span::raw(edit.display()).fg(theme::accent()));
            return Line::from(spans);
        }
        let value = self.display_value(id);
        let text = format_value(id, &value);
        let pending = self.pending(id);
        let inherited = self.inherited(id);
        let color = if pending {
            theme::accent()
        } else if inherited || self.layer_value(id) == id.default_value() {
            theme::text_muted()
        } else {
            theme::text()
        };
        spans.push(Span::raw(text).fg(color));
        if inherited {
            spans.push(Span::raw("  (inherited)").fg(theme::text_dim()));
        } else if pending {
            spans.push(Span::raw("  (unsaved)").fg(theme::warning()));
        }
        if id.restart_note().is_some() {
            spans.push(Span::raw("  *").fg(theme::warning()));
        }
        Line::from(spans)
    }

    fn view_note(&self, area: Rect, buf: &mut Buffer) {
        let [desc_area, detail_area] = Layout::vertical([Length(1), Length(1)]).areas(area);
        let Some(id) = self.selected_id() else {
            return;
        };
        let desc = truncate_spans(
            vec![Span::raw(id.description()).fg(theme::text_muted())],
            desc_area.width as usize,
        );
        Paragraph::new(Line::from(desc)).render(desc_area, buf);

        let line = if let Some(error) = &self.error {
            truncate_spans(
                vec![Span::raw(error.clone()).fg(theme::error())],
                detail_area.width as usize,
            )
        } else if let Some(note) = id.restart_note() {
            truncate_spans(
                vec![Span::raw(format!("* {note}")).fg(theme::warning())],
                detail_area.width as usize,
            )
        } else {
            Vec::new()
        };
        Paragraph::new(Line::from(line)).render(detail_area, buf);
    }
}

impl Default for SettingsEditor {
    fn default() -> Self {
        Self::new()
    }
}

fn next_choice(
    choices: &'static [&'static str],
    allow_unset: bool,
    current: &SettingValue,
) -> SettingValue {
    let current = match current {
        SettingValue::Choice(value) => value.clone(),
        _ => None,
    };
    let mut options: Vec<Option<&str>> = Vec::new();
    if allow_unset {
        options.push(None);
    }
    options.extend(choices.iter().map(|choice| Some(*choice)));
    let current_ref = current.as_deref();
    let index = options
        .iter()
        .position(|option| *option == current_ref)
        .unwrap_or(0);
    let next = options[(index + 1) % options.len()];
    SettingValue::Choice(next.map(str::to_string))
}

fn edit_text(value: &SettingValue) -> String {
    match value {
        SettingValue::Number(number) => number.to_string(),
        SettingValue::OptionalNumber(Some(number)) => number.to_string(),
        SettingValue::OptionalNumber(None) => String::new(),
        SettingValue::OptionalText(text) => text.clone().unwrap_or_default(),
        SettingValue::CellSize(Some((width, height))) => format!("{width}x{height}"),
        SettingValue::CellSize(None) => String::new(),
        SettingValue::Bool(_) | SettingValue::Choice(_) => String::new(),
    }
}

fn parse_cell_size(raw: &str) -> Result<Option<(u16, u16)>, String> {
    if raw.is_empty() {
        return Ok(None);
    }
    let mut parts = raw
        .split(['x', 'X', ',', ' ', '×'])
        .filter(|part| !part.is_empty());
    let width = parts
        .next()
        .ok_or_else(|| "cell size must be like 8x16".to_string())?;
    let height = parts
        .next()
        .ok_or_else(|| "cell size must be like 8x16".to_string())?;
    if parts.next().is_some() {
        return Err("cell size must be like 8x16".to_string());
    }
    let width: u16 = width
        .parse()
        .map_err(|_| "cell size width must be a positive number".to_string())?;
    let height: u16 = height
        .parse()
        .map_err(|_| "cell size height must be a positive number".to_string())?;
    if width == 0 || height == 0 {
        return Err("cell size must be greater than zero".to_string());
    }
    Ok(Some((width, height)))
}

fn format_value(id: SettingId, value: &SettingValue) -> String {
    match value {
        SettingValue::Bool(true) => "on".to_string(),
        SettingValue::Bool(false) => "off".to_string(),
        SettingValue::Choice(Some(choice)) => choice.clone(),
        SettingValue::Choice(None) => match id.kind() {
            SettingKind::Choice {
                allow_unset: true, ..
            } => "auto".to_string(),
            _ => "default".to_string(),
        },
        SettingValue::Number(number) => number.to_string(),
        SettingValue::OptionalNumber(Some(number)) => number.to_string(),
        SettingValue::OptionalNumber(None) => "unset".to_string(),
        SettingValue::OptionalText(Some(text)) => text.replace(['\n', '\r'], " "),
        SettingValue::OptionalText(None) => "unset".to_string(),
        SettingValue::CellSize(Some((width, height))) => format!("{width}x{height}"),
        SettingValue::CellSize(None) => "auto".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use termina::event::Modifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::NONE)
    }

    fn snapshot() -> SettingsSnapshot {
        let mut global = Config::default();
        global.ui.frame_rate = 30;
        let mut local = Config::default();
        local.ui.copy_on_select = true;
        let mut effective = global.clone();
        effective.ui.copy_on_select = true;
        effective.ui.frame_rate = 30;
        SettingsSnapshot {
            global,
            local,
            effective,
            global_path: PathBuf::from("/home/user/.config/shuvarie/config.kdl"),
            local_path: PathBuf::from("/proj/shuvarie.kdl"),
            local_writable: true,
            local_readonly_reason: None,
            explicit_config: false,
        }
    }

    fn opened() -> SettingsEditor {
        let mut editor = SettingsEditor::new();
        editor.open();
        editor.accept_snapshot(snapshot(), false);
        editor
    }

    fn select(editor: &mut SettingsEditor, id: SettingId) {
        editor.selected = SettingId::ALL
            .iter()
            .position(|candidate| *candidate == id)
            .expect("setting is in ALL");
        editor.recompute_offset();
    }

    #[test]
    fn opening_starts_on_global_with_no_drafts() {
        let editor = opened();
        assert_eq!(editor.scope, SettingsScope::Global);
        assert_eq!(editor.dirty_count(), 0);
        assert_eq!(
            editor.display_value(SettingId::UiFrameRate),
            SettingValue::Number(30)
        );
        // Local overrides are visible only on the local tab.
        assert_eq!(
            editor.display_value(SettingId::UiCopyOnSelect),
            SettingValue::Bool(false)
        );
    }

    #[test]
    fn toggling_a_bool_stages_a_draft_and_save_sends_it() {
        let mut editor = opened();
        select(&mut editor, SettingId::UiCopyOnSelect);
        assert!(editor.update(SettingsMessage::Activate).is_none());
        assert!(editor.pending(SettingId::UiCopyOnSelect));
        assert_eq!(editor.dirty_count(), 1);

        let Some(SettingsEffect::Save { scope, edits }) = editor.update(SettingsMessage::Save)
        else {
            panic!("saving with a draft must emit Save");
        };
        assert_eq!(scope, SettingsScope::Global);
        assert_eq!(
            edits,
            vec![SettingEdit {
                id: SettingId::UiCopyOnSelect,
                value: Some(SettingValue::Bool(true)),
            }]
        );
    }

    #[test]
    fn a_choice_cycles_through_all_values_and_wraps() {
        let mut editor = opened();
        select(&mut editor, SettingId::UiSidebar);
        // default is auto, so the first press moves to expanded
        editor.update(SettingsMessage::Activate);
        assert_eq!(
            editor.display_value(SettingId::UiSidebar),
            SettingValue::Choice(Some("expanded".to_string()))
        );
        editor.update(SettingsMessage::Activate);
        assert_eq!(
            editor.display_value(SettingId::UiSidebar),
            SettingValue::Choice(Some("collapsed".to_string()))
        );
        editor.update(SettingsMessage::Activate);
        assert_eq!(
            editor.display_value(SettingId::UiSidebar),
            SettingValue::Choice(Some("auto".to_string()))
        );
        // Back to the layer's own value (auto): the draft cleared itself.
        assert!(!editor.pending(SettingId::UiSidebar));
    }

    #[test]
    fn optional_choice_includes_auto_and_wraps_from_auto_to_first() {
        let mut editor = opened();
        select(&mut editor, SettingId::UiImageProtocol);
        // default unset is rendered as auto; first press picks halfblocks.
        assert_eq!(
            editor.display_value(SettingId::UiImageProtocol),
            SettingValue::Choice(None)
        );
        editor.update(SettingsMessage::Activate);
        assert_eq!(
            editor.display_value(SettingId::UiImageProtocol),
            SettingValue::Choice(Some("halfblocks".to_string()))
        );
        for expected in ["kitty", "sixel", "iterm2", "auto"] {
            editor.update(SettingsMessage::Activate);
            if expected == "auto" {
                assert_eq!(
                    editor.display_value(SettingId::UiImageProtocol),
                    SettingValue::Choice(None)
                );
            } else {
                assert_eq!(
                    editor.display_value(SettingId::UiImageProtocol),
                    SettingValue::Choice(Some(expected.to_string()))
                );
            }
        }
        assert!(!editor.pending(SettingId::UiImageProtocol));
    }

    #[test]
    fn number_edit_validates_range_and_keeps_editing_on_error() {
        let mut editor = opened();
        select(&mut editor, SettingId::AttachmentsMaxImages);
        editor.update(SettingsMessage::Activate);
        assert!(editor.editing.is_some());
        // clear the pre-filled "8" and type 200 (out of range)
        editor.update(SettingsMessage::ClearLine);
        for c in "200".chars() {
            editor.update(SettingsMessage::Input(c));
        }
        editor.update(SettingsMessage::CommitEdit);
        assert!(
            editor.editing.is_some(),
            "an invalid value stays in the editor"
        );
        assert!(
            editor
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("must be")
        );
        assert!(!editor.pending(SettingId::AttachmentsMaxImages));

        editor.update(SettingsMessage::ClearLine);
        for c in "16".chars() {
            editor.update(SettingsMessage::Input(c));
        }
        editor.update(SettingsMessage::CommitEdit);
        assert!(editor.editing.is_none());
        assert_eq!(
            editor.display_value(SettingId::AttachmentsMaxImages),
            SettingValue::Number(16)
        );
        assert!(editor.pending(SettingId::AttachmentsMaxImages));
    }

    #[test]
    fn optional_text_empty_commits_to_unset() {
        let mut editor = opened();
        select(&mut editor, SettingId::ShellPath);
        editor.update(SettingsMessage::Activate);
        for c in "/bin/zsh".chars() {
            editor.update(SettingsMessage::Input(c));
        }
        editor.update(SettingsMessage::CommitEdit);
        assert_eq!(
            editor.display_value(SettingId::ShellPath),
            SettingValue::OptionalText(Some("/bin/zsh".to_string()))
        );
        editor.update(SettingsMessage::Activate);
        editor.update(SettingsMessage::ClearLine);
        editor.update(SettingsMessage::CommitEdit);
        assert_eq!(
            editor.display_value(SettingId::ShellPath),
            SettingValue::OptionalText(None)
        );
        assert!(!editor.pending(SettingId::ShellPath));
    }

    #[test]
    fn cell_size_parses_and_empty_clears() {
        let mut editor = opened();
        select(&mut editor, SettingId::UiImageCellSize);
        editor.update(SettingsMessage::Activate);
        for c in "10x20".chars() {
            editor.update(SettingsMessage::Input(c));
        }
        editor.update(SettingsMessage::CommitEdit);
        assert_eq!(
            editor.display_value(SettingId::UiImageCellSize),
            SettingValue::CellSize(Some((10, 20)))
        );
        editor.update(SettingsMessage::Activate);
        editor.update(SettingsMessage::ClearLine);
        editor.update(SettingsMessage::CommitEdit);
        assert_eq!(
            editor.display_value(SettingId::UiImageCellSize),
            SettingValue::CellSize(None)
        );
        assert!(!editor.pending(SettingId::UiImageCellSize));
    }

    #[test]
    fn reset_stages_the_default_and_save_sends_a_none_edit() {
        let mut editor = opened();
        select(&mut editor, SettingId::UiFrameRate);
        editor.update(SettingsMessage::Reset);
        assert!(editor.pending(SettingId::UiFrameRate));
        let Some(SettingsEffect::Save { edits, .. }) = editor.update(SettingsMessage::Save) else {
            panic!("reset is a change");
        };
        assert_eq!(
            edits,
            vec![SettingEdit {
                id: SettingId::UiFrameRate,
                value: None,
            }],
            "a default value is sent as a reset, not an explicit default"
        );
    }

    #[test]
    fn local_tab_inherits_global_until_it_overrides() {
        let mut editor = opened();
        editor.update(SettingsMessage::NextTab);
        assert_eq!(editor.scope, SettingsScope::Local);
        // Frame rate is set globally (30); local has no override, so the row
        // displays and marks it as inherited.
        assert_eq!(
            editor.display_value(SettingId::UiFrameRate),
            SettingValue::Number(30)
        );
        assert!(editor.inherited(SettingId::UiFrameRate));
        // Copy-on-select is locally overridden, so it is not inherited.
        assert_eq!(
            editor.display_value(SettingId::UiCopyOnSelect),
            SettingValue::Bool(true)
        );
        assert!(!editor.inherited(SettingId::UiCopyOnSelect));

        // Resetting a local override sends a reset for the local scope.
        select(&mut editor, SettingId::UiCopyOnSelect);
        editor.update(SettingsMessage::Reset);
        let Some(SettingsEffect::Save { scope, edits }) = editor.update(SettingsMessage::Save)
        else {
            panic!("saving a local reset emits Save");
        };
        assert_eq!(scope, SettingsScope::Local);
        assert_eq!(
            edits,
            vec![SettingEdit {
                id: SettingId::UiCopyOnSelect,
                value: None,
            }]
        );
    }

    #[test]
    fn local_tab_refuses_to_save_when_read_only() {
        let mut snapshot = snapshot();
        snapshot.local_writable = false;
        snapshot.local_readonly_reason = Some("workspace config is not trusted".to_string());
        let mut editor = SettingsEditor::new();
        editor.open();
        editor.accept_snapshot(snapshot, false);
        editor.update(SettingsMessage::NextTab);
        select(&mut editor, SettingId::UiFrameRate);
        editor.update(SettingsMessage::Activate);
        editor.update(SettingsMessage::ClearLine);
        for c in "90".chars() {
            editor.update(SettingsMessage::Input(c));
        }
        editor.update(SettingsMessage::CommitEdit);
        assert!(editor.pending(SettingId::UiFrameRate));
        assert!(editor.update(SettingsMessage::Save).is_none());
        assert!(
            editor
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("not trusted"),
            "the error explains why the local layer is read-only"
        );
    }

    #[test]
    fn saved_snapshot_clears_only_the_saved_tabs_drafts() {
        let mut editor = opened();
        // Stage one edit per tab.
        select(&mut editor, SettingId::UiCopyOnSelect);
        editor.update(SettingsMessage::Activate);
        editor.update(SettingsMessage::NextTab);
        select(&mut editor, SettingId::RetryMaxRetries);
        editor.update(SettingsMessage::Activate);
        editor.update(SettingsMessage::ClearLine);
        for c in "4".chars() {
            editor.update(SettingsMessage::Input(c));
        }
        editor.update(SettingsMessage::CommitEdit);
        assert_eq!(editor.drafts_global.len(), 1);
        assert_eq!(editor.drafts_local.len(), 1);

        // Save the local tab: its drafts clear, the global draft survives.
        let effect = editor.update(SettingsMessage::Save);
        assert!(matches!(
            effect,
            Some(SettingsEffect::Save {
                scope: SettingsScope::Local,
                ..
            })
        ));
        editor.accept_snapshot(snapshot(), true);
        assert!(editor.drafts_local.is_empty());
        assert_eq!(editor.drafts_global.len(), 1);
    }

    #[test]
    fn editing_swallows_navigation_keys_and_esc_cancels_edit() {
        let mut editor = opened();
        select(&mut editor, SettingId::UiTitleMaxChars);
        editor.update(SettingsMessage::Activate);
        assert!(editor.editing.is_some());
        let esc = editor.map_event(&key(KeyCode::Escape));
        assert!(matches!(esc, Some(SettingsMessage::CancelEdit)));
        let tab = editor.map_event(&key(KeyCode::Tab));
        assert!(tab.is_none(), "Tab does not switch tabs while editing");
        let j = editor.map_event(&key(KeyCode::Char('j')));
        assert!(matches!(j, Some(SettingsMessage::Input('j'))));
        editor.update(SettingsMessage::CancelEdit);
        assert!(editor.editing.is_none());
        let esc = editor.map_event(&key(KeyCode::Escape));
        assert!(matches!(esc, Some(SettingsMessage::Close)));
    }

    #[test]
    fn ctrl_s_maps_to_save_only_when_not_editing() {
        let mut editor = opened();
        let save = KeyEvent::new(KeyCode::Char('s'), Modifiers::CONTROL);
        assert!(matches!(
            editor.map_event(&save),
            Some(SettingsMessage::Save)
        ));
        select(&mut editor, SettingId::UiTitleMaxChars);
        editor.update(SettingsMessage::Activate);
        assert!(editor.map_event(&save).is_none());
    }

    #[test]
    fn view_paints_tabs_paths_and_a_setting_row() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let editor = opened();
        // Keep the settings test independent of the process theme state.
        let _lock = theme::lock_for_tests();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| editor.view(frame, frame.area(), false))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let painted: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(painted.contains("Settings"), "dialog title: {painted:?}");
        assert!(painted.contains("Global") && painted.contains("Local"));
        assert!(painted.contains("Frame rate"));
        assert!(painted.contains("30"));
    }
}
