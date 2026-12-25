//! The GPG loopback passphrase prompt.
//!
//! When a shell command started by Shuvarie triggers a GPG operation and
//! GnuPG's loopback pinentry is enabled, gpg asks for the passphrase on its
//! controlling terminal instead of launching a pinentry program. The core
//! captures that prompt and raises this dialog; the answer is fed back to gpg
//! and never shown in the transcript. Loopback pinentry exits on a wrong
//! passphrase, so the core re-runs the command and opens this dialog again
//! with the attempt bumped (up to three attempts).

use std::collections::VecDeque;

use ratatui::layout::Alignment;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Padding, Paragraph};
use termina::event::{KeyCode, KeyEvent};

use super::components::{InputBuffer, flatten_newlines};
use super::theme;
use super::utils::text::wrap_text;
use super::utils::{alt, ctrl};

/// Rows the GPG prompt may wrap to before clipping with an ellipsis.
const MAX_PROMPT_ROWS: usize = 3;

/// Rows the triggering command may wrap to before clipping with an ellipsis.
const MAX_CONTEXT_ROWS: usize = 2;

#[derive(Debug, PartialEq, Eq)]
pub enum PassphraseMessage {
    Input(char),
    Paste(String),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Submit,
    Cancel,
}

pub enum PassphraseEffect {
    /// The user submitted `passphrase` (empty is allowed), or `None` when they
    /// cancelled the prompt.
    Answer { id: u64, passphrase: Option<String> },
}

struct Prompt {
    id: u64,
    prompt: String,
    command: String,
    /// 1-based attempt number for the command run.
    attempt: usize,
    /// The attempt count the core gives up at.
    max_attempts: usize,
}

/// The passphrase dialog. Modal while open: it owns typing and editing keys
/// and reports the answer for the current prompt; prompts that arrive while
/// one is already open wait in FIFO order.
pub struct PassphraseUI {
    pub open: bool,
    current: Option<Prompt>,
    pending: VecDeque<Prompt>,
    /// The typed passphrase. Never painted; only its length and cursor are.
    buffer: InputBuffer,
}

impl PassphraseUI {
    pub fn new() -> Self {
        Self {
            open: false,
            current: None,
            pending: VecDeque::new(),
            buffer: InputBuffer::new(),
        }
    }

    pub fn open(
        &mut self,
        id: u64,
        prompt: String,
        command: String,
        attempt: usize,
        max_attempts: usize,
    ) {
        let prompt = Prompt {
            id,
            prompt,
            command,
            attempt,
            max_attempts,
        };
        if self.open {
            self.pending.push_back(prompt);
            return;
        }
        self.begin(prompt);
    }

    fn begin(&mut self, prompt: Prompt) {
        self.current = Some(prompt);
        self.open = true;
        self.buffer.clear();
    }

    /// Finish the current prompt and show the next queued one, if any.
    fn advance(&mut self) {
        self.buffer.clear();
        match self.pending.pop_front() {
            Some(next) => self.begin(next),
            None => {
                self.open = false;
                self.current = None;
            }
        }
    }

    /// Close the dialog and drop every queued prompt (session reset, stream
    /// cancellation).
    pub fn close(&mut self) {
        self.open = false;
        self.current = None;
        self.pending.clear();
        self.buffer.clear();
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<PassphraseMessage> {
        if !self.open {
            return None;
        }
        if ctrl(key) {
            return match key.code {
                KeyCode::Char('a') => Some(PassphraseMessage::Home),
                KeyCode::Char('e') => Some(PassphraseMessage::End),
                KeyCode::Char('b') => Some(PassphraseMessage::Left),
                KeyCode::Char('f') => Some(PassphraseMessage::Right),
                KeyCode::Char('d') => Some(PassphraseMessage::Delete),
                KeyCode::Char('h') => Some(PassphraseMessage::Backspace),
                _ => None,
            };
        }
        if alt(key) {
            return None;
        }
        match key.code {
            KeyCode::Enter => Some(PassphraseMessage::Submit),
            KeyCode::Escape => Some(PassphraseMessage::Cancel),
            KeyCode::Backspace => Some(PassphraseMessage::Backspace),
            KeyCode::Delete => Some(PassphraseMessage::Delete),
            KeyCode::Left => Some(PassphraseMessage::Left),
            KeyCode::Right => Some(PassphraseMessage::Right),
            KeyCode::Home => Some(PassphraseMessage::Home),
            KeyCode::End => Some(PassphraseMessage::End),
            KeyCode::Char(c) => Some(PassphraseMessage::Input(c)),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: PassphraseMessage) -> Option<PassphraseEffect> {
        if !self.open {
            return None;
        }
        match msg {
            PassphraseMessage::Input(c) => {
                self.buffer.insert_char(c);
                None
            }
            PassphraseMessage::Paste(text) => {
                self.buffer.insert_str(&flatten_newlines(&text));
                None
            }
            PassphraseMessage::Backspace => {
                self.buffer.backspace();
                None
            }
            PassphraseMessage::Delete => {
                self.buffer.delete();
                None
            }
            PassphraseMessage::Left => {
                self.buffer.left();
                None
            }
            PassphraseMessage::Right => {
                self.buffer.right();
                None
            }
            PassphraseMessage::Home => {
                self.buffer.place_cursor(0);
                None
            }
            PassphraseMessage::End => {
                let end = self.buffer.value.len();
                self.buffer.place_cursor(end);
                None
            }
            PassphraseMessage::Submit => {
                let id = self.current.as_ref()?.id;
                let passphrase = self.buffer.value.clone();
                self.advance();
                Some(PassphraseEffect::Answer {
                    id,
                    passphrase: Some(passphrase),
                })
            }
            PassphraseMessage::Cancel => {
                let id = self.current.as_ref()?.id;
                self.advance();
                Some(PassphraseEffect::Answer {
                    id,
                    passphrase: None,
                })
            }
        }
    }

    /// Height the prompt wants at the given content width: measured at the
    /// inner width the symmetric(2, 1) padded block paints at.
    pub fn desired_height(&self, width: usize) -> u16 {
        let inner = width.max(10) as u16 - 4;
        (self.build_lines(inner).len() as u16) + 2
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect) {
        if !self.open {
            return;
        }
        let block = Block::new()
            .bg(theme::surface())
            .padding(Padding::symmetric(2, 1));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let lines = self.build_lines(inner.width);
        frame.render_widget(Paragraph::new(lines).alignment(Alignment::Left), inner);
    }

    fn build_lines(&self, width: u16) -> Vec<Line<'static>> {
        let Some(current) = &self.current else {
            return Vec::new();
        };
        let width = width.max(10) as usize;
        let mut header = vec![
            Span::raw("▸ ").fg(theme::accent()),
            Span::raw("GPG passphrase").fg(theme::accent()).bold(),
        ];
        if current.max_attempts > 1 {
            header.push(
                Span::raw(format!(
                    " · attempt {}/{}",
                    current.attempt, current.max_attempts
                ))
                .fg(theme::text_dim()),
            );
        }
        let mut lines = vec![Line::from(header), Line::from("")];

        let prompt = current.prompt.trim();
        let mut prompt_rows = wrap_text(prompt, width);
        let clipped = prompt_rows.len() > MAX_PROMPT_ROWS;
        prompt_rows.truncate(MAX_PROMPT_ROWS);
        for (i, row) in prompt_rows.into_iter().enumerate() {
            let row = if clipped && i + 1 == MAX_PROMPT_ROWS {
                format!("{row}…")
            } else {
                row
            };
            lines.push(Line::from(Span::raw(row).fg(theme::text())));
        }

        let context = format!("for `{}`", current.command.trim());
        let mut context_rows = wrap_text(&context, width);
        let clipped = context_rows.len() > MAX_CONTEXT_ROWS;
        context_rows.truncate(MAX_CONTEXT_ROWS);
        for (i, row) in context_rows.into_iter().enumerate() {
            let row = if clipped && i + 1 == MAX_CONTEXT_ROWS {
                format!("{row}…")
            } else {
                row
            };
            lines.push(Line::from(Span::raw(row).fg(theme::text_dim())));
        }

        if current.attempt > 1 {
            lines.push(Line::from(
                Span::raw("Wrong passphrase, try again").fg(theme::error()),
            ));
        }

        lines.push(Line::from(""));
        lines.push(self.input_line());
        lines.push(theme::help_line(&[("Enter", "submit"), ("Esc", "cancel")]));
        lines
    }

    /// The masked input row with a block cursor. The passphrase is never
    /// painted, only one bullet per typed character.
    fn input_line(&self) -> Line<'static> {
        let mut spans = vec![Span::raw("▸ ").fg(theme::accent())];
        let len = self.buffer.value.chars().count();
        let cursor = self.buffer.cursor_char_index();
        for i in 0..len {
            if i == cursor {
                spans.push(Span::styled(
                    "•",
                    Style::new().fg(theme::surface()).bg(theme::accent()),
                ));
            } else {
                spans.push(Span::raw("•").fg(theme::text()));
            }
        }
        if cursor >= len {
            spans.push(Span::styled(" ", Style::new().bg(theme::accent())));
        }
        Line::from(spans)
    }
}

impl Default for PassphraseUI {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termina::event::Modifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::empty())
    }

    fn opened() -> PassphraseUI {
        let mut ui = PassphraseUI::new();
        ui.open(
            1,
            "Enter passphrase: ".into(),
            "git commit -m \"sign\"".into(),
            1,
            3,
        );
        ui
    }

    #[test]
    fn types_masks_and_submits_the_passphrase() {
        let mut ui = opened();
        for c in "hunter2".chars() {
            assert_eq!(
                ui.map_event(&key(KeyCode::Char(c))),
                Some(PassphraseMessage::Input(c))
            );
            ui.update(PassphraseMessage::Input(c));
        }
        let rendered: String = ui
            .build_lines(60)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("•••••••"), "{rendered:?}");
        assert!(!rendered.contains("hunter2"), "the passphrase is masked");

        // Editing: backspace the last char, then append.
        ui.update(PassphraseMessage::Backspace);
        ui.update(PassphraseMessage::Input('3'));
        let effect = ui.update(PassphraseMessage::Submit).unwrap();
        let PassphraseEffect::Answer { id, passphrase } = effect;
        assert_eq!(id, 1);
        assert_eq!(passphrase.as_deref(), Some("hunter3"));
        assert!(!ui.open);
    }

    #[test]
    fn escape_cancels_the_prompt() {
        let mut ui = opened();
        ui.update(PassphraseMessage::Input('x'));
        let effect = ui.update(PassphraseMessage::Cancel).unwrap();
        let PassphraseEffect::Answer { id, passphrase } = effect;
        assert_eq!(id, 1);
        assert_eq!(passphrase, None);
        assert!(!ui.open);
    }

    #[test]
    fn editing_moves_the_cursor_within_the_passphrase() {
        let mut ui = opened();
        for c in "abcd".chars() {
            ui.update(PassphraseMessage::Input(c));
        }
        // Home then Delete removes the first char; End then Backspace the
        // last. A mid-string insert and a delete at the cursor finish it.
        ui.update(PassphraseMessage::Home);
        ui.update(PassphraseMessage::Delete);
        ui.update(PassphraseMessage::End);
        ui.update(PassphraseMessage::Backspace);
        ui.update(PassphraseMessage::Left);
        ui.update(PassphraseMessage::Input('X'));
        ui.update(PassphraseMessage::Delete);
        let effect = ui.update(PassphraseMessage::Submit).unwrap();
        let PassphraseEffect::Answer { passphrase, .. } = effect;
        assert_eq!(passphrase.as_deref(), Some("bX"));
    }

    #[test]
    fn paste_flattens_newlines() {
        let mut ui = opened();
        ui.update(PassphraseMessage::Paste("line1\nline2".into()));
        let effect = ui.update(PassphraseMessage::Submit).unwrap();
        let PassphraseEffect::Answer { passphrase, .. } = effect;
        assert_eq!(passphrase.as_deref(), Some("line1 line2"));
        assert_eq!(ui.map_event(&key(KeyCode::Enter)), None, "closed");
    }

    #[test]
    fn queued_prompts_open_after_the_current_one() {
        let mut ui = opened();
        ui.open(
            2,
            "Repeat passphrase:".into(),
            "gpg --symmetric".into(),
            1,
            3,
        );
        assert_eq!(ui.pending.len(), 1);
        let first = ui.update(PassphraseMessage::Submit).unwrap();
        let PassphraseEffect::Answer { id, .. } = first;
        assert_eq!(id, 1);
        assert!(ui.open, "the queued prompt takes over");
        let second = ui.update(PassphraseMessage::Cancel).unwrap();
        let PassphraseEffect::Answer { id, passphrase } = second;
        assert_eq!(id, 2);
        assert_eq!(passphrase, None);
        assert!(!ui.open);
    }

    #[test]
    fn prompt_names_the_command_and_the_bindings() {
        let ui = opened();
        let rendered: Vec<String> = ui
            .build_lines(60)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect();
        assert_eq!(rendered[0], "▸ GPG passphrase · attempt 1/3");
        assert_eq!(rendered[2], "Enter passphrase:");
        assert_eq!(rendered[3], "for `git commit -m \"sign\"`");
        assert!(
            !rendered
                .iter()
                .any(|line| line.contains("Wrong passphrase")),
            "the first attempt is not flagged as rejected: {rendered:?}"
        );
        assert!(rendered.last().unwrap().contains("Enter submit"));
        assert!(rendered.last().unwrap().contains("Esc cancel"));
    }

    #[test]
    fn retry_prompt_shows_the_attempt_and_the_rejection() {
        let mut ui = PassphraseUI::new();
        ui.open(
            2,
            "Enter passphrase:".into(),
            "git commit -m \"sign\"".into(),
            2,
            3,
        );
        let rendered: String = ui
            .build_lines(60)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("▸ GPG passphrase · attempt 2/3"),
            "{rendered:?}"
        );
        assert!(
            rendered.contains("Wrong passphrase, try again"),
            "{rendered:?}"
        );
        assert!(
            ui.buffer.value.is_empty(),
            "the retry starts with an empty input"
        );
    }
}
