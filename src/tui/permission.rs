use std::collections::VecDeque;

use ratatui::layout::Alignment;
use ratatui::prelude::*;
use ratatui::widgets::{Block, Padding, Paragraph};
use shuvarie_core::PermissionAnswer;
use termina::event::{KeyCode, KeyEvent};

use super::theme;
use super::utils::text::wrap_text;

#[derive(Debug, PartialEq, Eq)]
pub enum PermissionMessage {
    Allow,
    AllowSession,
    AllowDirSession,
    Deny,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PermissionEffect {
    Decide { id: u64, decision: PermissionAnswer },
}

/// One ask as the prompt shows it: the id whose decision it reports, the
/// description, and which session grants it offers.
struct Ask {
    id: u64,
    description: String,
    allow_session: bool,
    allow_dir: bool,
}

/// The permission prompt floating above the input while a tool call is
/// paused on an `ask` verdict: Enter (or `y`) allows, Escape (or `n`) denies,
/// `s` grants the ask for the rest of the session when it is rememberable,
/// and `d` grants everything in the asked file's directory for the session
/// when the ask is about a file path.
///
/// One prompt shows at a time; asks that arrive while one is open wait in
/// FIFO order. A single reply can announce several tool calls at once and the
/// concurrent ones can each hit an `ask` verdict together, so a later ask
/// must not replace the open one: its id would be lost and the core would wait
/// for a decision that can never arrive, wedging that tool call for the rest
/// of the turn.
pub struct PermissionUI {
    pub id: u64,
    pub open: bool,
    pub description: String,
    /// Whether the ask can be granted for the whole session (paths and
    /// commands; scene confirmations are one-shot).
    pub allow_session: bool,
    /// Whether the ask is about a file path, so the grant can be widened to
    /// everything in the asked file's directory for the session.
    pub allow_dir: bool,
    pending: VecDeque<Ask>,
}

const MAX_VIEW_ROWS: usize = 10;

impl PermissionUI {
    pub fn new() -> Self {
        Self {
            id: 0,
            open: false,
            description: String::new(),
            allow_session: false,
            allow_dir: false,
            pending: VecDeque::new(),
        }
    }

    pub fn open(&mut self, id: u64, description: String, allow_session: bool, allow_dir: bool) {
        let ask = Ask {
            id,
            description,
            allow_session,
            allow_dir,
        };
        if self.open {
            self.pending.push_back(ask);
            return;
        }
        self.begin(ask);
    }

    fn begin(&mut self, ask: Ask) {
        self.id = ask.id;
        self.open = true;
        self.description = ask.description;
        self.allow_session = ask.allow_session;
        self.allow_dir = ask.allow_dir;
    }

    /// Finish the current ask and show the next queued one, if any.
    fn advance(&mut self) {
        match self.pending.pop_front() {
            Some(next) => self.begin(next),
            None => self.close(),
        }
    }

    /// Close the dialog and drop every queued ask (session reset, session
    /// load, stream cancellation).
    pub fn close(&mut self) {
        self.open = false;
        self.description.clear();
        self.allow_session = false;
        self.allow_dir = false;
        self.pending.clear();
    }

    /// How many asks wait behind the one showing.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.pending.len()
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<PermissionMessage> {
        if !self.open {
            return None;
        }
        match key.code {
            KeyCode::Enter => Some(PermissionMessage::Allow),
            KeyCode::Escape => Some(PermissionMessage::Deny),
            KeyCode::Char('y') | KeyCode::Char('a') => Some(PermissionMessage::Allow),
            KeyCode::Char('s') if self.allow_session => Some(PermissionMessage::AllowSession),
            KeyCode::Char('d') if self.allow_dir => Some(PermissionMessage::AllowDirSession),
            KeyCode::Char('n') => Some(PermissionMessage::Deny),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: PermissionMessage) -> Option<PermissionEffect> {
        if !self.open {
            return None;
        }
        let id = self.id;
        match msg {
            PermissionMessage::Allow => {
                self.advance();
                Some(PermissionEffect::Decide {
                    id,
                    decision: PermissionAnswer::Allow,
                })
            }
            PermissionMessage::AllowSession => {
                self.advance();
                Some(PermissionEffect::Decide {
                    id,
                    decision: PermissionAnswer::AllowSession,
                })
            }
            PermissionMessage::AllowDirSession => {
                self.advance();
                Some(PermissionEffect::Decide {
                    id,
                    decision: PermissionAnswer::AllowDirSession,
                })
            }
            PermissionMessage::Deny => {
                self.advance();
                Some(PermissionEffect::Decide {
                    id,
                    decision: PermissionAnswer::Deny,
                })
            }
        }
    }

    /// Height the prompt wants at the given content width: measured at the
    /// inner width the symmetric(2, 1) padded block paints at.
    pub fn desired_height(&self, width: usize) -> u16 {
        let inner = (width.max(10) as u16).saturating_sub(4);
        let lines = self.build_lines(inner, usize::MAX).len();
        (lines.min(MAX_VIEW_ROWS) as u16) + 2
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

        let lines = self.build_lines(inner.width, inner.height as usize);
        frame.render_widget(Paragraph::new(lines).alignment(Alignment::Left), inner);
    }

    fn build_lines(&self, width: u16, max_rows: usize) -> Vec<Line<'static>> {
        let width = width.max(10);
        let mut lines = vec![
            Line::from(vec![
                Span::raw("▸ ").fg(theme::accent()),
                Span::raw("Permission required").fg(theme::accent()).bold(),
            ]),
            Line::from(""),
        ];
        for text in self.description.lines() {
            if lines.len() + 1 >= max_rows {
                break;
            }
            let mut first = true;
            for chunk in wrap_text(text, width as usize) {
                let styled = if first {
                    Span::raw(chunk).fg(theme::text())
                } else {
                    Span::raw(chunk).fg(theme::text_dim())
                };
                first = false;
                lines.push(Line::from(styled));
                if lines.len() + 1 >= max_rows {
                    break;
                }
            }
        }
        let mut help = vec![("Enter/y", "allow")];
        if self.allow_session {
            help.push(("s", "this session"));
        }
        if self.allow_dir {
            help.push(("d", "all in dir"));
        }
        help.push(("Esc/n", "deny"));
        lines.push(theme::help_line(&help));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_description_rows() {
        let mut ui = PermissionUI::new();
        ui.open(1, "a short note".to_string(), false, false);
        assert_eq!(ui.build_lines(40, usize::MAX).len(), 4);
    }

    #[test]
    fn session_key_only_when_rememberable() {
        let mut ui = PermissionUI::new();
        ui.open(1, "desc".to_string(), true, false);
        assert_eq!(
            ui.map_event(&key(KeyCode::Char('s'))),
            Some(PermissionMessage::AllowSession)
        );
        assert_eq!(
            ui.update(PermissionMessage::AllowSession),
            Some(PermissionEffect::Decide {
                id: 1,
                decision: PermissionAnswer::AllowSession,
            })
        );
        ui.open(2, "desc".to_string(), false, false);
        assert_eq!(ui.map_event(&key(KeyCode::Char('s'))), None);
        assert_eq!(
            ui.map_event(&key(KeyCode::Enter)),
            Some(PermissionMessage::Allow)
        );
    }

    #[test]
    fn dir_key_only_for_path_asks() {
        let mut ui = PermissionUI::new();
        ui.open(1, "desc".to_string(), true, true);
        assert_eq!(
            ui.map_event(&key(KeyCode::Char('d'))),
            Some(PermissionMessage::AllowDirSession)
        );
        assert_eq!(
            ui.update(PermissionMessage::AllowDirSession),
            Some(PermissionEffect::Decide {
                id: 1,
                decision: PermissionAnswer::AllowDirSession,
            })
        );
        // Non-path asks (commands, tools, scene confirms) hide the option, so
        // `d` is not bound to anything there.
        ui.open(2, "desc".to_string(), true, false);
        assert_eq!(ui.map_event(&key(KeyCode::Char('d'))), None);
        assert_eq!(
            ui.map_event(&key(KeyCode::Char('s'))),
            Some(PermissionMessage::AllowSession)
        );
        ui.open(3, "desc".to_string(), false, false);
        assert_eq!(ui.map_event(&key(KeyCode::Char('d'))), None);
    }

    #[test]
    fn escape_and_n_deny() {
        let mut ui = PermissionUI::new();
        // Path asks grant with `d`, so deny must stay on Escape and `n`.
        ui.open(1, "desc".to_string(), true, true);
        assert_eq!(
            ui.map_event(&key(KeyCode::Escape)),
            Some(PermissionMessage::Deny)
        );
        assert_eq!(
            ui.map_event(&key(KeyCode::Char('n'))),
            Some(PermissionMessage::Deny)
        );
    }

    /// A second ask that arrives while one is open waits rather than
    /// replacing it: its id is answered only after the first is decided.
    #[test]
    fn concurrent_asks_queue_instead_of_overwriting() {
        let mut ui = PermissionUI::new();
        ui.open(1, "first".to_string(), true, false);
        ui.open(2, "second".to_string(), false, false);
        assert_eq!(ui.queued(), 1);
        assert_eq!(ui.id, 1, "the first ask stays on screen");
        assert_eq!(ui.description, "first");

        assert_eq!(
            ui.update(PermissionMessage::Allow),
            Some(PermissionEffect::Decide {
                id: 1,
                decision: PermissionAnswer::Allow,
            })
        );
        assert!(ui.open, "the queued ask takes the prompt");
        assert_eq!(ui.id, 2);
        assert_eq!(ui.description, "second");
        assert!(!ui.allow_session, "its options are the queued ask's own");
        assert_eq!(ui.queued(), 0);

        assert_eq!(
            ui.update(PermissionMessage::Deny),
            Some(PermissionEffect::Decide {
                id: 2,
                decision: PermissionAnswer::Deny,
            })
        );
        assert!(!ui.open, "nothing is left to show");
    }

    /// Closing the dialog (session reset, load, stream cancellation) drops
    /// the queue too, so a stale ask can never surface on the next turn.
    #[test]
    fn close_drops_the_queued_asks() {
        let mut ui = PermissionUI::new();
        ui.open(1, "first".to_string(), false, false);
        ui.open(2, "second".to_string(), false, false);
        ui.close();
        assert!(!ui.open);
        assert_eq!(ui.queued(), 0);

        ui.open(3, "third".to_string(), false, false);
        assert!(ui.open);
        assert_eq!(ui.id, 3, "a fresh ask opens immediately after close");
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, termina::event::Modifiers::empty())
    }
}
