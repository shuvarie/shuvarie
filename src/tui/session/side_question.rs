//! The `/btw` side-question panel: a detached fork of the conversation rendered
//! in the history pane. The core's side run never persists or touches the main
//! session, so the panel keeps its own [`Chat`] model and never feeds the main
//! chat, the sidebar, or the busy status row.

use ratatui::layout::Constraint::{Length, Min};
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;
use shuvarie_core::SideQuestionEvent;
use termina::event::{KeyCode, KeyEvent, KeyEventKind};

use super::chat::{Chat, ChatMessage};
use crate::tui::spinner;
use crate::tui::theme;
use crate::tui::utils::{alt, ctrl};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideQuestionMessage {
    ScrollUp,
    ScrollDown,
    ScrollHalfPageUp,
    ScrollHalfPageDown,
    ScrollPageUp,
    ScrollPageDown,
    /// Escape: stop a running side question (via [`SideQuestionEffect::Cancel`])
    /// or just close the finished panel.
    Dismiss,
    /// A key the panel takes while it is open but does nothing with.
    Swallow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideQuestionEffect {
    /// Close a finished panel; nothing to cancel.
    Close,
    /// Close the panel and stop the running side question.
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SideStatus {
    #[default]
    Idle,
    Running,
    Done,
    Stopped,
    Failed,
}

/// The side-question panel: open while a `/btw` answer is shown, with its own
/// chat model for the forked turn.
pub struct SideQuestionPanel {
    open: bool,
    status: SideStatus,
    error: Option<String>,
    chat: Chat,
}

impl SideQuestionPanel {
    pub fn new() -> Self {
        Self {
            open: false,
            status: SideStatus::Idle,
            error: None,
            chat: Chat::new(),
        }
    }

    /// Open the panel on a fresh side question: the question's prompt is in
    /// the chat, the answer is running, and any previous fork's chat is gone.
    pub fn start(&mut self, question: String) {
        self.chat.update(ChatMessage::Reset);
        self.chat.update(ChatMessage::BeginUserTurn {
            content: question,
            attachments: Vec::new(),
        });
        self.open = true;
        self.status = SideStatus::Running;
        self.error = None;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn is_running(&self) -> bool {
        self.open && self.status == SideStatus::Running
    }

    pub fn has_running_tool_blocks(&self) -> bool {
        self.open && self.chat.has_running_tool_blocks()
    }

    pub fn scrollbar_wake(&self) -> Option<std::time::Duration> {
        self.open.then(|| self.chat.scrollbar_wake()).flatten()
    }

    /// Reset the panel on a session change: close it and drop the fork's chat.
    pub fn reset(&mut self) {
        self.close();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.status = SideStatus::Idle;
        self.error = None;
        self.chat.update(ChatMessage::Reset);
    }

    pub fn spinner_tick(&mut self) {
        if self.open {
            self.chat.update(ChatMessage::SpinnerUpdate);
        }
    }

    pub fn scrollbar_tick(&mut self) {
        if self.open {
            self.chat.update(ChatMessage::ScrollbarTick);
        }
    }

    pub fn theme_changed(&mut self) {
        if self.open {
            self.chat.update(ChatMessage::ThemeChanged);
        }
    }

    pub fn wheel(&mut self, up: bool) {
        if !self.open {
            return;
        }
        self.chat.wheel(up);
    }

    /// Apply one core side-question event. Only a new `Started` can open a
    /// closed panel; late events from a cancelled run are dropped, so a closed
    /// panel never gets repopulated by a straggler.
    pub fn update(&mut self, event: SideQuestionEvent) {
        if !matches!(event, SideQuestionEvent::Started { .. }) && !self.open {
            return;
        }
        match event {
            SideQuestionEvent::Started { question } => {
                self.start(question);
            }
            SideQuestionEvent::Token { content } => {
                self.chat.update(ChatMessage::TokenReceived { content });
            }
            SideQuestionEvent::Reasoning { content } => {
                self.chat.update(ChatMessage::ReasoningReceived { content });
            }
            SideQuestionEvent::ToolStarted {
                name,
                args,
                parent,
                call_id,
                waiting,
            } => {
                self.chat.update(ChatMessage::ToolStarted {
                    name,
                    args,
                    parent,
                    call_id: Some(call_id),
                    waiting,
                });
            }
            SideQuestionEvent::ToolRunning {
                name,
                parent,
                call_id,
            } => {
                self.chat.update(ChatMessage::ToolRunning {
                    name,
                    parent,
                    call_id: Some(call_id),
                });
            }
            SideQuestionEvent::ToolFinished {
                name,
                ok,
                output,
                parent,
                file_change,
                streams,
                duration_ms,
                call_id,
            } => {
                self.chat.update(ChatMessage::ToolFinished {
                    name,
                    ok,
                    output,
                    parent,
                    file_change,
                    streams,
                    duration_ms,
                    call_id: Some(call_id),
                });
            }
            SideQuestionEvent::ToolOutput {
                tool,
                parent,
                call_id,
                stdout,
                stderr,
            } => {
                self.chat.update(ChatMessage::ToolOutput {
                    tool,
                    parent,
                    call_id,
                    stdout,
                    stderr,
                });
            }
            SideQuestionEvent::ToolFileChange {
                tool,
                parent,
                call_id,
                file_change,
            } => {
                self.chat.update(ChatMessage::ToolFileChange {
                    tool,
                    parent,
                    call_id: Some(call_id),
                    file_change,
                });
            }
            SideQuestionEvent::ToolWaiting {
                tool,
                parent,
                call_id,
                waiting_for,
            } => {
                self.chat.update(ChatMessage::ToolWaiting {
                    tool,
                    parent,
                    call_id: Some(call_id),
                    waiting_for,
                });
            }
            SideQuestionEvent::SubagentStarted {
                title,
                instruction,
                call_id,
                waiting,
            } => {
                self.chat.update(ChatMessage::SubagentStarted {
                    title,
                    instruction,
                    call_id: Some(call_id),
                    waiting,
                });
            }
            SideQuestionEvent::SubagentFinished {
                ok,
                output: _,
                duration_ms,
                call_id,
            } => {
                self.chat.update(ChatMessage::SubagentFinished {
                    ok,
                    duration_ms,
                    call_id: Some(call_id),
                });
            }
            SideQuestionEvent::SubagentText { parent, text } => {
                self.chat.update(ChatMessage::SubagentText { parent, text });
            }
            SideQuestionEvent::SubagentReasoning { parent, text } => {
                self.chat
                    .update(ChatMessage::SubagentReasoning { parent, text });
            }
            SideQuestionEvent::Done => {
                self.chat.update(ChatMessage::StreamDone);
                self.status = SideStatus::Done;
            }
            SideQuestionEvent::Cancelled => {
                self.chat.update(ChatMessage::StreamCancelled);
                self.status = SideStatus::Stopped;
            }
            SideQuestionEvent::Error { error } => {
                self.chat.update(ChatMessage::StreamError {
                    error: error.clone(),
                });
                self.status = SideStatus::Failed;
                self.error = Some(error);
            }
        }
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<SideQuestionMessage> {
        if !self.open {
            return None;
        }
        if key.kind != KeyEventKind::Press {
            return Some(SideQuestionMessage::Swallow);
        }
        if ctrl(key) {
            return match key.code {
                KeyCode::Char('b') => Some(SideQuestionMessage::ScrollPageUp),
                KeyCode::Char('f') => Some(SideQuestionMessage::ScrollPageDown),
                KeyCode::Char('u') => Some(SideQuestionMessage::ScrollHalfPageUp),
                KeyCode::Char('d') => Some(SideQuestionMessage::ScrollHalfPageDown),
                _ => Some(SideQuestionMessage::Swallow),
            };
        }
        if alt(key) && key.code == KeyCode::Char('v') {
            return Some(SideQuestionMessage::ScrollHalfPageUp);
        }
        match key.code {
            KeyCode::Escape => Some(SideQuestionMessage::Dismiss),
            KeyCode::Up | KeyCode::Char('k') => Some(SideQuestionMessage::ScrollUp),
            KeyCode::Down | KeyCode::Char('j') => Some(SideQuestionMessage::ScrollDown),
            KeyCode::PageUp => Some(SideQuestionMessage::ScrollPageUp),
            KeyCode::PageDown => Some(SideQuestionMessage::ScrollPageDown),
            _ => Some(SideQuestionMessage::Swallow),
        }
    }

    /// Apply a panel key. Closing mutates the panel; a running side question
    /// also asks the session to cancel the core's detached run.
    pub fn update_key(&mut self, msg: SideQuestionMessage) -> Option<SideQuestionEffect> {
        match msg {
            SideQuestionMessage::ScrollUp => {
                self.chat.update(ChatMessage::ScrollUp);
                None
            }
            SideQuestionMessage::ScrollDown => {
                self.chat.update(ChatMessage::ScrollDown);
                None
            }
            SideQuestionMessage::ScrollHalfPageUp => {
                self.chat.update(ChatMessage::ScrollHalfPageUp);
                None
            }
            SideQuestionMessage::ScrollHalfPageDown => {
                self.chat.update(ChatMessage::ScrollHalfPageDown);
                None
            }
            SideQuestionMessage::ScrollPageUp => {
                self.chat.update(ChatMessage::ScrollPageUp);
                None
            }
            SideQuestionMessage::ScrollPageDown => {
                self.chat.update(ChatMessage::ScrollPageDown);
                None
            }
            SideQuestionMessage::Dismiss => {
                let cancel = self.is_running();
                self.close();
                Some(if cancel {
                    SideQuestionEffect::Cancel
                } else {
                    SideQuestionEffect::Close
                })
            }
            SideQuestionMessage::Swallow => None,
        }
    }

    /// The pre-frame layout pass for the side panel's chat: the body sits
    /// between the header/divider rows and the note row.
    pub fn layout(&mut self, area: Rect) {
        if !self.open || area.is_empty() {
            return;
        }
        let [_, _, body_area, _] =
            Layout::vertical([Length(1), Length(1), Min(0), Length(1)]).areas(area);
        self.chat.layout(body_area);
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect) {
        if !self.open || area.is_empty() {
            return;
        }
        let [header_area, divider_area, body_area, note_area] =
            Layout::vertical([Length(1), Length(1), Min(0), Length(1)]).areas(area);

        let (glyph, status) = match self.status {
            SideStatus::Running => (spinner::spinner(), "running"),
            SideStatus::Done => (Span::raw("✓").fg(theme::success()).bold(), "done"),
            SideStatus::Stopped => (Span::raw("■").fg(theme::warning()).bold(), "stopped"),
            SideStatus::Failed => (Span::raw("✗").fg(theme::error()).bold(), "error"),
            SideStatus::Idle => (Span::raw(" "), ""),
        };
        let header = Line::from(vec![
            glyph,
            Span::raw(" "),
            Span::raw("Side question").fg(theme::accent()).bold(),
            Span::raw(format!(" · {status}")).fg(theme::text_muted()),
            Span::raw("  "),
            Span::raw("not saved").fg(theme::text_dim()),
        ]);
        frame.render_widget(Paragraph::new(header), header_area);

        let divider =
            Line::from(Span::raw("─".repeat(usize::from(area.width))).fg(theme::text_muted()));
        frame.render_widget(Paragraph::new(divider), divider_area);

        self.chat.view(frame, body_area, None);

        let note = match &self.error {
            Some(error) => Line::from(vec![
                Span::raw("✗ ").fg(theme::error()),
                Span::raw(error.clone()).fg(theme::error()),
            ]),
            None => Line::from(""),
        };
        frame.render_widget(Paragraph::new(note), note_area);
    }
}

impl Default for SideQuestionPanel {
    fn default() -> Self {
        Self::new()
    }
}
