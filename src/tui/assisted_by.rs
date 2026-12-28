use ratatui::layout::{Constraint::*, Layout, Rect};
use ratatui::prelude::*;
use ratatui::widgets::{Paragraph, Wrap};
use termina::event::{KeyCode, KeyEvent};

use shuvarie_core::{AssistedByConfig, ModelUsage};

use super::{popup, popup::centered_rect, theme};

/// The default trailer's lead, styled apart from the rest of the line.
const PREFIX: &str = "Assisted-By: ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistedByMessage {
    /// Copy the trailer to the clipboard.
    Copy,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistedByEffect {
    Copy { content: String },
    Close,
}

/// The `/assisted-by` popup: shows the `Assisted-By:` trailer built from the
/// session's per-model usage and the configured `assisted-by` format (`Enter`
/// copies it, `Escape` closes). The model list is snapshotted and the trailer
/// rendered at open; a turn committing while the popup is up refreshes the
/// content on the next open.
pub struct AssistedByPopup {
    pub open: bool,
    trailer: String,
    has_models: bool,
    copied: bool,
}

impl AssistedByPopup {
    pub fn new() -> Self {
        Self {
            open: false,
            trailer: String::new(),
            has_models: false,
            copied: false,
        }
    }

    /// Open the popup with the session's deduped per-model usage, rendered
    /// through `config`'s assisted-by format.
    pub fn open(&mut self, config: &AssistedByConfig, models: Vec<ModelUsage>) {
        self.open = true;
        self.has_models = !models.is_empty();
        self.trailer = shuvarie_core::assisted_by::render(config, &models);
        self.copied = false;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.trailer.clear();
        self.has_models = false;
        self.copied = false;
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<AssistedByMessage> {
        match key.code {
            KeyCode::Enter => Some(AssistedByMessage::Copy),
            KeyCode::Escape => Some(AssistedByMessage::Cancel),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: AssistedByMessage) -> Option<AssistedByEffect> {
        if !self.open {
            return None;
        }
        match msg {
            AssistedByMessage::Copy => {
                if !self.has_models {
                    return None;
                }
                self.copied = true;
                Some(AssistedByEffect::Copy {
                    content: self.trailer.clone(),
                })
            }
            AssistedByMessage::Cancel => {
                self.close();
                Some(AssistedByEffect::Close)
            }
        }
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect, dimmed: bool) {
        if !self.open {
            return;
        }
        let popup = centered_rect(70, 30, area);
        popup::dialog(frame, popup, "Assisted By", dimmed, |inner, buf| {
            if inner.width == 0 || inner.height == 0 {
                return;
            }

            let [body_area, _spacer, help_area] =
                Layout::vertical([Min(1), Length(1), Length(1)]).areas(inner);

            if !self.has_models {
                Paragraph::new("No models used yet in this session.")
                    .fg(theme::text_muted())
                    .render(body_area, buf);
            } else {
                let line = self.styled_trailer();
                Paragraph::new(line)
                    .wrap(Wrap { trim: false })
                    .render(body_area, buf);
            }

            let help = if self.copied {
                theme::help_line(&[("Enter", "copied"), ("Esc", "close")])
            } else {
                theme::help_line(&[("Enter", "copy"), ("Esc", "close")])
            };
            Paragraph::new(help)
                .fg(theme::text_muted())
                .render(help_area, buf);
        });
    }

    /// The rendered trailer line, with the default `Assisted-By: ` lead styled
    /// in the accent color when the format begins with it.
    fn styled_trailer(&self) -> Line<'static> {
        match self.trailer.strip_prefix(PREFIX) {
            Some(rest) => Line::from(vec![
                Span::styled(PREFIX, Style::new().fg(theme::accent())),
                Span::styled(rest.to_string(), Style::new().fg(theme::text())),
            ]),
            None => Line::from(Span::styled(
                self.trailer.clone(),
                Style::new().fg(theme::text()),
            )),
        }
    }
}

impl Default for AssistedByPopup {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, termina::event::Modifiers::NONE)
    }

    fn usage(code: &str, scene: Option<&str>) -> ModelUsage {
        ModelUsage {
            code: code.to_string(),
            scene: scene.map(str::to_string),
        }
    }

    #[test]
    fn enter_copies_the_trailer_and_keeps_the_popup_open() {
        let mut popup = AssistedByPopup::new();
        popup.open(
            &AssistedByConfig::default(),
            vec![
                usage("glm-5.3-flash", None),
                usage("deepseek-v4", Some("Plan")),
            ],
        );
        assert_eq!(
            popup.update(AssistedByMessage::Copy),
            Some(AssistedByEffect::Copy {
                content: "Assisted-By: Shuvarie:glm-5.3-flash, deepseek-v4".into()
            })
        );
        assert!(popup.open, "copy keeps the popup open");
    }

    #[test]
    fn custom_format_renders_through_the_popup() {
        let mut popup = AssistedByPopup::new();
        let config = AssistedByConfig {
            format: Some("{{ agent }}:{{ codes | join(\", \") }} via {{ agent }}".to_string()),
        };
        popup.open(
            &config,
            vec![
                usage("glm-5.3-flash", None),
                usage("deepseek-v4", Some("Plan")),
            ],
        );
        assert_eq!(
            popup.update(AssistedByMessage::Copy),
            Some(AssistedByEffect::Copy {
                content: "Shuvarie:glm-5.3-flash, deepseek-v4 via Shuvarie".into()
            })
        );
    }

    #[test]
    fn escape_closes_the_popup() {
        let mut popup = AssistedByPopup::new();
        popup.open(
            &AssistedByConfig::default(),
            vec![usage("glm-5.3-flash", None)],
        );
        assert_eq!(
            popup.update(AssistedByMessage::Cancel),
            Some(AssistedByEffect::Close)
        );
        assert!(!popup.open);
        assert_eq!(popup.update(AssistedByMessage::Copy), None);
    }

    #[test]
    fn empty_session_copies_nothing() {
        let mut popup = AssistedByPopup::new();
        popup.open(&AssistedByConfig::default(), Vec::new());
        assert_eq!(popup.update(AssistedByMessage::Copy), None);
        assert!(popup.open, "an empty popup stays open");
    }

    #[test]
    fn updates_ignored_while_closed() {
        let mut popup = AssistedByPopup::new();
        assert_eq!(popup.update(AssistedByMessage::Copy), None);
        assert_eq!(popup.update(AssistedByMessage::Cancel), None);
    }

    #[test]
    fn map_event_routes_enter_and_escape() {
        let popup = AssistedByPopup::new();
        assert_eq!(
            popup.map_event(&key(KeyCode::Enter)),
            Some(AssistedByMessage::Copy)
        );
        assert_eq!(
            popup.map_event(&key(KeyCode::Escape)),
            Some(AssistedByMessage::Cancel)
        );
        assert_eq!(popup.map_event(&key(KeyCode::Char('q'))), None);
    }
}
