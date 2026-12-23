use std::cell::Cell;
use std::time::{Duration, Instant};

use ratatui::layout::{Alignment, Constraint::*, Layout, Rect};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Padding, Paragraph};
use shuvarie_db::StoredScroll;
use shuvarie_llm::{AttachmentKind, TokenUsage, format_size};
use termina::event::{KeyCode, KeyEvent, KeyEventKind};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::tui::paste_path::{self, Payload};
use crate::tui::utils::{KeyMap, alt, ctrl};

use super::commands::{self, CommandAction, CommandRef};
use super::components::{TextArea, TextAreaEffect, TextAreaMessage};
use super::git_status;
use super::guard::{SlashGuard, SlashGuardMessage};
use super::passphrase::{PassphraseEffect, PassphraseMessage, PassphraseUI};
use super::permission::{PermissionEffect, PermissionMessage, PermissionUI};
use super::question::{QuestionEffect, QuestionMessage, QuestionUI};
use super::sidebar::{Sidebar, SidebarMessage};
use super::slash::{SlashMenu, SlashMessage};
use super::spinner::SpinnerKind;
use super::theme;
use super::unstaged::{PendingSend, UnstagedGuard, UnstagedMessage};
use shuvarie_core::{KeyAction, SideQuestionEvent, Skill};

pub mod bash;
pub mod blocks;
pub mod chat;
pub mod md_cache;
pub mod media;
pub mod search;
pub mod segment;
pub mod side_question;
pub mod tree;
pub mod virtualizer;

pub use bash::BashMessage;
pub use chat::{ChatMessage, DrawerMove};
pub use search::{SearchMessage, SearchPrompt};
use segment::BlockAddr;

/// The glyph painted in the vertical bar marking the focused item: a thin
/// centred rule so it reads as a marker beside the content, not as text.
const FOCUS_BAR: &str = "│";

/// The header title shown until the session has one of its own; the terminal
/// tab title falls back to it too.
pub const NEW_SESSION_TITLE: &str = "New Session";

/// The width of the left column reserved for the focus bar.
const FOCUS_BAR_WIDTH: u16 = 1;

/// What kind of page a [`SessionScreen`] paints: a full session (sidebar,
/// chat, composer), or a `/btw` side question's own read-only tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenMode {
    #[default]
    Session,
    /// A `/btw` side question in its own tab: the side panel fills the page
    /// and there is no composer or sidebar.
    SideQuestion,
}

/// Paint the focused-item vertical bar over the left margin column `x` for
/// rows `top..bottom`.
fn paint_focus_bar(buf: &mut Buffer, x: u16, top: u16, bottom: u16) {
    for y in top..bottom {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(FOCUS_BAR);
            cell.set_style(Style::new().fg(theme::accent()));
        }
    }
}

/// Dim every cell of `area`: the main chat behind an open drawer recedes.
fn dim_area(buf: &mut Buffer, area: Rect) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_style(
                    Style::new()
                        .fg(theme::text_muted())
                        .bg(theme::bg())
                        .add_modifier(Modifier::DIM),
                );
            }
        }
    }
}

/// Which surface keyboard focus currently belongs to: the prompt composer, or
/// one block of the chat history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Focus {
    #[default]
    Input,
    Chat(BlockAddr),
}

/// Focus-shift requests from the key map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMessage {
    /// Return focus to the prompt composer.
    Input,
    /// Move focus into the chat, on its newest block.
    Chat,
    /// Move focus to the previous chat block.
    PrevBlock,
    /// Move focus to the next chat block, leaving for the composer past the
    /// last one.
    NextBlock,
    /// Move focus to the chat's first block (`g`).
    FirstBlock,
    /// Move focus to the chat's last block (`G`).
    LastBlock,
    /// Toggle expand/collapse of the focused chat block.
    ToggleFocused,
}

/// A one-line, width-bounded preview of a subagent instruction for the status
/// row.
fn preview(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= 40 {
        flat
    } else {
        let mut out: String = flat.chars().take(39).collect();
        out.push('…');
        out
    }
}

/// Status shown while a sent turn waits for the model's first output (no
/// token, reasoning chunk, or tool call has arrived yet).
const INITIALIZING_STATUS: &str = "Initializing...";
/// Status shown while a compaction summarizer call runs (auto overflow and
/// manual `/compact` alike).
const COMPACTING_STATUS: &str = "Compacting context...";
/// Status shown between a compaction finishing and the replayed turn starting
/// (auto overflow) or the compacted session reloading (manual `/compact`).
const COMPACT_RESUME_STATUS: &str = "Resuming after compaction...";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Down,
    Drag,
    Up,
}

pub enum SessionMessage {
    Text(TextAreaMessage),
    Chat(ChatMessage),
    Focus(FocusMessage),
    /// A tool call paused on an `ask` permission rule; `id` routes the
    /// decision back through [`SessionEffect::PermissionDecide`].
    PermissionRequested {
        id: u64,
        description: String,
        allow_session: bool,
        allow_dir: bool,
    },
    Permission(PermissionMessage),
    /// A shell command paused on a GPG loopback passphrase prompt; `id` routes
    /// the answer back through [`SessionEffect::PassphraseAnswer`].
    /// `attempt`/`max_attempts` drive the retry indicator: a rejected
    /// passphrase re-runs the command and asks again with the attempt bumped.
    PassphraseRequested {
        id: u64,
        prompt: String,
        command: String,
        attempt: usize,
        max_attempts: usize,
    },
    Passphrase(PassphraseMessage),
    /// Left-button mouse activity at a terminal cell. Routed by zone: the
    /// input area, the bash popup (swallowed), then the chat history pane.
    Mouse {
        kind: MouseKind,
        column: u16,
        row: u16,
    },
    /// A mouse-wheel scroll at a terminal cell. Routed by zone: the bash
    /// popup scrolls its own output, the chat history pane scrolls itself.
    Wheel {
        up: bool,
        column: u16,
        row: u16,
    },
    /// The pointer moved with no button held: forwarded to the chat model so
    /// the scrollbar can reveal itself while the pointer hovers its gutter.
    Hover {
        column: u16,
        row: u16,
    },
    CopySelection,
    CutSelection,
    CancelRequested,
    EscapePressed,
    ShowError {
        error: String,
    },
    ClearError,
    /// A transient informational status line in the status row (e.g. the
    /// `/export` destination path); the next busy-state event replaces it.
    ShowStatus {
        status: String,
    },
    /// Replaces the session's skill list (mirrors what the sidebar shows).
    SetSkills {
        skills: Vec<Skill>,
    },
    /// Replaces the session's custom-command list; the slash menu mirrors it.
    SetCustomCommands {
        commands: Vec<shuvarie_core::CustomCommand>,
    },
    /// Run a custom command picked from the Ctrl+M menu: expand its template
    /// (menu launches carry no arguments) and send it.
    RunCustomCommand {
        name: String,
    },
    /// Per-request usage added to the sidebar's running totals;
    /// `context_tokens` is the request's context footprint when it came from
    /// the main stream (workers run separate conversations), so the sidebar
    /// can anchor its context-occupancy display on the latest one.
    UsageUpdate {
        usage: TokenUsage,
        cost: f64,
        context_tokens: Option<u64>,
    },
    /// Authoritative cumulative usage sent after a turn commits; replaces the
    /// sidebar's running totals so live per-request updates resync.
    UsageSnapshot {
        usage: TokenUsage,
        cost: f64,
    },
    UpdateConfig {
        provider: Option<String>,
        model: Option<String>,
        /// The label the status row shows for the model: the catalog's display
        /// name when it has one, else the model id.
        model_display: Option<String>,
        variant: Option<String>,
        context_length: Option<u64>,
        /// The peak/off-peak schedule governing the model, when the catalog
        /// declares one (`None` hides the sidebar's countdown).
        peaks: Option<shuvarie_core::peaks::PeakSchedule>,
    },
    QuestionAsked {
        id: u64,
        questions: Vec<shuvarie_core::QuestionPrompt>,
    },
    Question(QuestionMessage),
    Slash(SlashMessage),
    /// The slash-command guardrail prompt: `Enter` sends the held submit
    /// anyway, `Esc` aborts it and hands the text back to the composer.
    SlashGuard(SlashGuardMessage),
    /// A `/btw` side question's stream update. It drives the side panel only
    /// and leaves the main chat, busy status, and session untouched.
    SideQuestion(SideQuestionEvent),
    /// A key routed to the open `/btw` side-question panel.
    Side(side_question::SideQuestionMessage),
    /// The unstaged-files guard prompt: `s` stages and sends, `c` sends anyway,
    /// `Esc` aborts.
    Unstaged(UnstagedMessage),
    /// Reply to [`SessionEffect::ProbeAttachments`]: the pending attachments'
    /// previews, order-aligned with the requested paths. Stale tokens (an
    /// older probe) are dropped.
    AttachmentsProbed {
        token: u64,
        items: Vec<shuvarie_core::attachments::AttachmentProbe>,
    },
    /// A bracketed paste that decodes to a file-drop candidate: the payload as
    /// pasted (`text`), and the path it decoded to (`path`). The composer's
    /// paste router only checks the *shape* — deciding whether this really is a
    /// file needs the filesystem, so the accept step lives here (see
    /// [`crate::tui::paste_path`]).
    PastedPath {
        text: String,
        path: String,
    },
    /// A dropped or pasted file path: hold it as a pending attachment. This is
    /// the accept step's target: [`SessionMessage::PastedPath`] lands here once
    /// it has confirmed the payload names a file. (The attach finder's picks
    /// enter through `attach_picked` instead.)
    Attach {
        path: String,
    },
    /// The core read an image off the system clipboard for the composer: hold
    /// the staged file as a pending attachment. `probe` is computed core-side
    /// (the bytes are already staged, so no round trip is needed).
    ClipboardAttached {
        path: String,
        probe: shuvarie_core::attachments::AttachmentProbe,
    },
    /// Read an image off the system clipboard and attach it (Ctrl+Shift+V /
    /// Alt+Shift+V).
    AttachClipboard,
    /// Open the media viewer over the session's images (the `/images` slash
    /// command, or a click on an image region): `sha` is the image to land
    /// on (`None` = the most recent).
    OpenMediaViewer {
        sha: Option<String>,
    },
    /// The theme palette changed (theme picker preview/apply/restore or a
    /// config reload): repaint the chat's cached turn renders and the
    /// sidebar's cached lines with the new palette.
    ThemeChanged,
    /// Sidebar control: collapse toggle (Ctrl+W) and pref/width updates.
    Sidebar(SidebarMessage),
    /// The config's key bindings, resolved for this run. Every screen gets the
    /// same map so a rebound key behaves identically across tabs.
    SetKeyMap {
        keys: KeyMap,
    },
    /// `[ui] copy-on-select`: copy the chat selection on mouse-up.
    SetCopyOnSelect {
        enabled: bool,
    },
    /// A bash-mode (`!`) run's display-only popup: start, live output,
    /// finish, or Escape dismissal.
    Bash(bash::BashMessage),
    /// Chat search mode: edits in the floating tooltip update the live
    /// highlight needle; `SearchMessage::Exit` closes the mode.
    Search(SearchMessage),
    /// A retryable connection failure; the core task re-sends the turn after
    /// `delay_ms`. Shows a red countdown in the status row, led by the failure's
    /// own text (`message`) — the short `reason` label only stands in when the
    /// provider reported nothing.
    RetryScheduled {
        reason: String,
        message: String,
        attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
    },
    /// An LLM compaction summarizer call is running after a context-budget
    /// overflow. No stream events arrive until `CompactionFinished`, so the
    /// busy indicator must stay armed or the screen stops rendering for the
    /// whole call.
    CompactionStarted,
    /// The compaction summarizer call finished; the core replays the
    /// interrupted turn.
    CompactionFinished,
    /// A compaction did something worth a line of status without it being a
    /// failure — today, a retained tail larger than its ceiling, which leaves
    /// the session over budget and will compact again next turn.
    CompactionNotice {
        text: String,
    },
    Reset,
    Loaded {
        id: uuid::Uuid,
        title: String,
        session: shuvarie_core::Session,
    },
    /// The session forked: the active path ends at a different node now
    /// (an `/undo` fork, a `/tree` fork, or a `/tree` walk to a reply —
    /// from a tool row or the reply row itself); the chat pane rebuilds
    /// from the reloaded session and the forked-away prompt may be
    /// recalled into the input.
    Forked {
        session: shuvarie_core::Session,
        /// The forked-away user prompt, recalled into the input area; `None`
        /// when the fork re-sends automatically (replay / overflow continue) or
        /// recalls nothing (marker, tool-row, and reply-row walks). A turn
        /// retry does not reload the pane — it continues the in-flight turn.
        prompt: Option<String>,
    },
    /// A manual compaction (`/compact`) finished: the summary sits in the
    /// active path with the kept tail under it. The chat pane rebuilds from
    /// the reloaded session; unlike [`SessionMessage::Forked`], no turn
    /// resumes and the busy state ends here.
    SessionCompacted {
        session: shuvarie_core::Session,
    },
    /// The session's per-model usage changed (a turn committed or a partial
    /// turn was persisted): the full deduped list, first-use ordered, for the
    /// `/assisted-by` popup. `session_id` lets a stale event from a
    /// just-left session be dropped.
    ModelsUsed {
        session_id: uuid::Uuid,
        models: Vec<shuvarie_core::ModelUsage>,
    },
    /// A user turn started streaming in the core: either an accepted submit
    /// or a dispatched steered prompt. Renders the user prompt (with its
    /// attachments) and arms the busy indicator; when `steered`, the first
    /// queued entry also leaves the chat display.
    TurnStarted {
        content: String,
        attachments: Vec<shuvarie_llm::Attachment>,
        steered: bool,
    },
    /// Recall a steered prompt into the input area (Alt+Up / Alt+Shift+Up).
    RecallSteered {
        stacked: bool,
    },
    /// The core answered a recall request: the recalled content, or `None`
    /// when nothing was queued.
    SteeredRecalled {
        stacked: bool,
        content: Option<String>,
    },
    /// The render loop's spinner wake: refresh the animated spinner renders
    /// (the chat's cached turns and the sidebar's cached lines).
    SpinnerUpdate,
    /// The render loop's scrollbar wake: repeat a held track press, or repaint
    /// the idle fade.
    ScrollbarTick,
    /// The render loop's countdown wake: refresh the sidebar's peak/off-peak
    /// countdown.
    PeakTick,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum BusyKind {
    #[default]
    Idle,
    /// A turn is sent and the status row waits on the model's first output.
    Initializing,
    Generating,
    Tool,
    Waiting,
}

/// A scheduled turn retry, rendered as a red countdown in the status
/// row (`<message>. Retry in <seconds>s [<attempt>/<cap>]`). `message` is the
/// failed turn's own error text — collapsed to one display line so a multi-line
/// provider body cannot break the row — because a rate-limit rejection and a
/// dropped socket read very differently; the core's short `reason` only stands
/// in when the provider reported nothing.
#[derive(Debug, Clone)]
pub(crate) struct RetryWait {
    pub(crate) message: String,
    pub(crate) attempt: usize,
    pub(crate) max_attempts: usize,
    pub(crate) deadline: std::time::Instant,
}

impl RetryWait {
    /// The row state for one scheduled retry. `message` is the failed turn's own
    /// error text, flattened to the single line the status row has room for;
    /// the core's short `reason` label stands in when the provider reported
    /// nothing at all.
    fn new(
        reason: String,
        message: &str,
        attempt: usize,
        max_attempts: usize,
        deadline: std::time::Instant,
    ) -> Self {
        let message = single_line(message);
        Self {
            message: if message.is_empty() { reason } else { message },
            attempt,
            max_attempts,
            deadline,
        }
    }
}

/// In-progress todo rows shown in the strip under the title bar; further
/// items collapse into an overflow hint row.
const MAX_WORKING_ROWS: usize = 3;

const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(500);

/// Minimum columns left for the workspace path+branch on the collapsed
/// footer line; below it the hints keep the whole row.
const MIN_WORKSPACE_COLS: usize = 12;

/// Columns left for the workspace path+branch on the collapsed footer line,
/// after the key hints and a two-column gap; `None` when that leaves less
/// than [`MIN_WORKSPACE_COLS`].
fn workspace_footer_budget(footer_width: u16, hints_width: usize) -> Option<usize> {
    let budget = usize::from(footer_width).saturating_sub(hints_width + 2);
    (budget >= MIN_WORKSPACE_COLS).then_some(budget)
}

/// `theme::help_line` over the owned key labels a configured binding produces.
fn key_hints(bindings: &[(String, &'static str)]) -> Line<'static> {
    let pairs: Vec<(&str, &str)> = bindings
        .iter()
        .map(|(key, label)| (key.as_str(), *label))
        .collect();
    theme::help_line(&pairs)
}

/// The session screen: sidebar, title bar with the working-todos strip, chat
/// history pane (a [`chat::Chat`] TEA model), input, question prompt, slash
/// menu, status row, and footer.
pub struct SessionScreen {
    /// Whether this is a full session or a `/btw` side-question tab.
    mode: ScreenMode,
    pub input: TextArea,
    pub question: QuestionUI,
    pub permission: PermissionUI,
    pub passphrase: PassphraseUI,
    slash: SlashMenu,
    /// The slash-command guardrail: a literal send held back for confirmation
    /// (see [`SlashGuard`]).
    slash_guard: SlashGuard,
    /// The unstaged-files guard: a new turn held back while the workspace's
    /// worktree has changes that are not staged (see [`UnstagedGuard`]).
    unstaged: UnstagedGuard,
    pub chat: chat::Chat,
    /// The `/btw` side-question panel: a detached fork's streaming answer,
    /// rendered in the history pane while it is open. Never feeds the main
    /// chat, the sidebar, or the busy status row.
    side: side_question::SideQuestionPanel,
    /// Floating display-only window for the latest bash-mode run.
    pub bash: bash::BashPopup,
    /// Chat search mode: the floating needle tooltip and its state.
    pub search: SearchPrompt,
    busy_kind: BusyKind,
    pub status: Option<String>,
    pub sidebar: Sidebar,
    provider: Option<String>,
    model: Option<String>,
    /// The model's display name (e.g. `Claude Sonnet 4.5`), shown on the status
    /// row. `None` falls back to the model id.
    model_display: Option<String>,
    variant: Option<String>,
    pub session_id: Option<uuid::Uuid>,
    pub session_title: Option<String>,
    pub error: Option<String>,
    pub(crate) retry: Option<RetryWait>,
    last_escape: Option<Instant>,
    working_todos: Vec<shuvarie_core::tools::todos::TodoItem>,
    /// The session's todo chapters, and which one is current (`/todo` reads
    /// the current chapter at open).
    todo_board: shuvarie_core::tools::todos::TodoBoard,
    skills: Vec<Skill>,
    custom_commands: Vec<shuvarie_core::CustomCommand>,
    /// Last painted layout rects, for mouse zone routing between frames.
    input_area: Cell<Rect>,
    history_area: Cell<Rect>,
    /// Copy the chat selection on mouse-up (`[ui] copy-on-select`).
    copy_on_select: bool,
    /// The resolved `keys { … }` bindings for this screen's chords and hints.
    keys: KeyMap,
    /// Which item currently holds keyboard focus (input by default).
    focus: Focus,
    /// The session's deduped per-model usage (first-use ordered), rebuilt on
    /// load and extended live; the `/assisted-by` popup reads it at open.
    pub models_used: Vec<shuvarie_core::ModelUsage>,
    /// The composer's pending attachments (picked from the finder, dropped,
    /// pasted, or read off the clipboard) plus their probe round-trip: the
    /// pending token, the path set the last issued probe carried, and the core
    /// requests `sync_compose` queues (flushed by the app hop).
    pending_token: u64,
    requested_probes: Vec<String>,
    pending: Vec<PendingAttachment>,
    deferred_effects: Vec<SessionEffect>,
}

impl SessionScreen {
    pub fn new() -> Self {
        let mut screen = Self {
            mode: ScreenMode::Session,
            input: TextArea::with_max_height("Type a message", 8),
            question: QuestionUI::new(),
            permission: PermissionUI::new(),
            passphrase: PassphraseUI::new(),
            slash: SlashMenu::new(),
            slash_guard: SlashGuard::new(),
            unstaged: UnstagedGuard::new(),
            chat: chat::Chat::new(),
            side: side_question::SideQuestionPanel::new(),
            bash: bash::BashPopup::new(),
            search: SearchPrompt::new(),
            busy_kind: BusyKind::Idle,
            status: None,
            sidebar: Sidebar::new(),
            provider: None,
            model: None,
            model_display: None,
            variant: None,
            session_id: None,
            session_title: None,
            error: None,
            retry: None,
            last_escape: None,
            working_todos: Vec::new(),
            todo_board: shuvarie_core::tools::todos::TodoBoard::default(),
            skills: Vec::new(),
            custom_commands: Vec::new(),
            input_area: Cell::new(Rect::default()),
            history_area: Cell::new(Rect::default()),
            copy_on_select: false,
            keys: KeyMap::default(),
            focus: Focus::Input,
            models_used: Vec::new(),
            pending_token: 0,
            requested_probes: Vec::new(),
            pending: Vec::new(),
            deferred_effects: Vec::new(),
        };
        // The composer opens focused; the paint state goes in the same way
        // every update refreshes it.
        screen.sync_input_style();
        screen
    }

    /// A screen for a `/btw` side question's own tab: the side panel opens on
    /// `question` and fills the page, with no composer or sidebar. `title` is
    /// the tab/window title (the question summary).
    pub fn new_side_question(question: String, title: String) -> Self {
        let mut screen = Self::new();
        screen.mode = ScreenMode::SideQuestion;
        screen.session_title = Some(title);
        screen.side.start(question);
        screen
    }

    #[cfg(test)]
    pub fn is_side_question_tab(&self) -> bool {
        self.mode == ScreenMode::SideQuestion
    }

    pub fn is_streaming(&self) -> bool {
        self.chat.is_streaming()
    }

    pub fn is_busy(&self) -> bool {
        self.busy_kind != BusyKind::Idle
    }

    /// The wall-clock delay until the chat scrollbar's idle fade, so the render
    /// loop repaints once the bar has to disappear.
    pub fn scrollbar_wake(&self) -> Option<Duration> {
        if self.side.is_open() {
            self.side.scrollbar_wake()
        } else {
            self.chat.scrollbar_wake()
        }
    }

    /// Whether the `/btw` side-question panel has work animating (a running
    /// side turn or a running tool block inside it), for the render loop's
    /// spinner wake.
    pub fn side_question_running(&self) -> bool {
        self.side.is_running() || self.side.has_running_tool_blocks()
    }

    #[cfg(test)]
    pub fn side_question_open(&self) -> bool {
        self.side.is_open()
    }

    /// The wide status-row spinner currently animating, if any.
    pub(crate) fn busy_spinner(&self) -> Option<SpinnerKind> {
        match self.busy_kind {
            BusyKind::Idle => None,
            BusyKind::Initializing => Some(SpinnerKind::Initializing),
            BusyKind::Generating => Some(SpinnerKind::Generating),
            BusyKind::Tool => Some(SpinnerKind::Tool),
            BusyKind::Waiting => Some(SpinnerKind::Waiting),
        }
    }

    pub fn has_messages(&self) -> bool {
        self.chat.has_messages()
    }

    /// Whether the visible history contains at least one user prompt (drives
    /// the `gen-title` availability).
    pub fn has_user_turn(&self) -> bool {
        self.chat.has_user_turn()
    }

    /// The session to leave and its persisted chat scroll position; `None`
    /// when no session row is loaded yet, so there is nothing to save.
    pub fn scroll_save(&self) -> Option<(uuid::Uuid, StoredScroll)> {
        Some((self.session_id?, self.chat.scroll_save()))
    }

    /// Bash mode: the prompt starts with `!`, so a submit runs the rest as a
    /// local shell command instead of prompting the agent.
    pub fn is_bash_mode(&self) -> bool {
        self.input.buffer.value.starts_with('!')
    }

    /// Expand a `/skill:<name> [args]` submit into the skill's prompt
    /// content. `Ok(None)` when the text is not a skill invocation;
    /// `Err(reason)` for an unknown skill or an unreadable SKILL.md.
    fn expand_skill(&self, content: &str) -> Result<Option<String>, String> {
        let Some(invocation) = commands::parse_skill_invocation(content) else {
            return Ok(None);
        };
        let skill = self
            .skills
            .iter()
            .find(|s| s.name == invocation.name)
            .ok_or_else(|| format!("unknown skill: {}", invocation.name))?;
        skill
            .invocation_content(invocation.args.as_deref())
            .map(Some)
            .map_err(|e| format!("failed to read skill {}: {e}", invocation.name))
    }

    /// Expand a `/<name> [args]` submit into the custom command's prompt
    /// content plus its `model` override. `Ok(None)` when the text is not a
    /// custom invocation (no custom command claims the name, so the submit
    /// falls through to skill parsing and a literal send); `Err(reason)` for
    /// an unreadable `command.md`.
    fn expand_custom(&self, content: &str) -> Result<Option<(String, Option<String>)>, String> {
        let Some(invocation) = commands::parse_custom_invocation(content) else {
            return Ok(None);
        };
        let Some(command) = self
            .custom_commands
            .iter()
            .find(|c| c.name == invocation.name)
        else {
            return Ok(None);
        };
        command
            .invocation_content(invocation.args.as_deref())
            .map(|content| Some((content, command.model.clone())))
            .map_err(|e| format!("failed to read command {}: {e}", invocation.name))
    }

    /// Run a slash-menu / command-menu selection: builtins dispatch through
    /// [`SessionEffect::RunCommand`]; custom commands expand immediately
    /// (menu launches carry no args).
    fn run_command_ref(&mut self, action: CommandRef) -> Option<SessionEffect> {
        match action {
            CommandRef::Builtin(action) => Some(SessionEffect::RunCommand {
                action: CommandRef::Builtin(action),
                args: None,
            }),
            CommandRef::Custom { name, model: _ } => self.run_custom(&name, None),
        }
    }

    /// Expand and send a custom command by name; `args` feed the
    /// `{{arguments}}` placeholder (or trail the template).
    fn run_custom(&mut self, name: &str, args: Option<String>) -> Option<SessionEffect> {
        let Some(command) = self.custom_commands.iter().find(|c| c.name == name) else {
            self.error = Some(format!("unknown command: {name}"));
            return None;
        };
        let attachments: Vec<String> = self.pending.iter().map(|a| a.path.clone()).collect();
        match command.invocation_content(args.as_deref()) {
            // A menu launch starts a model turn like any other submit, so it
            // answers the unstaged-files prompt too. There is no composer draft
            // behind it, so an abort simply drops the send.
            Ok(content) => self.send_turn(content, attachments, command.model.clone(), None),
            Err(error) => {
                self.error = Some(format!("failed to read command {name}: {error}"));
                None
            }
        }
    }

    /// Enter chat search mode: open the floating tooltip seeded with
    /// `initial` (the `/search <args>` form; `None` reopens with the previous
    /// text) and highlight it in the chat right away.
    pub fn open_search(&mut self, initial: Option<&str>) {
        self.search.open(initial);
        self.chat.set_search(self.search.needle());
    }

    /// Hold a file the `/attach` dialog picked as a pending attachment. The
    /// strip is the composer's own state, so the picker hands its choice back
    /// here rather than keeping it; the probe for the new chip is queued for
    /// the app hop to send.
    pub fn attach_picked(&mut self, path: String) {
        self.push_pending(path, PendingOrigin::Picked, None);
        self.sync_compose();
    }

    /// The pending attachments in strip order, for the surface that paints or
    /// edits them (`/manage-attachments`).
    pub fn pending_attachments(&self) -> &[PendingAttachment] {
        &self.pending
    }

    /// Drop the pending attachment at `index` (`/manage-attachments`'s remove).
    /// The remaining set is re-probed under a fresh token, so a probe still in
    /// flight for the old set cannot land on the wrong chip. `false` when
    /// `index` is out of range.
    pub fn remove_attachment(&mut self, index: usize) -> bool {
        if index >= self.pending.len() {
            return false;
        }
        self.pending.remove(index);
        self.sync_compose();
        true
    }

    /// Move the pending attachment at `from` to position `to`, shifting the rows
    /// between (`/manage-attachments`'s reorder). The strip's order is the send
    /// order, so the move is the whole point. The token bump
    /// [`SessionScreen::sync_compose`] makes for the new order drops replies to
    /// the probe of the old one.
    pub fn move_attachment(&mut self, from: usize, to: usize) -> bool {
        if from >= self.pending.len() || to >= self.pending.len() || from == to {
            return false;
        }
        let attachment = self.pending.remove(from);
        self.pending.insert(to, attachment);
        self.sync_compose();
        true
    }

    /// The pending attachment paths, in strip order. (The app's picker checks
    /// what its pick landed as.)
    #[cfg(test)]
    pub fn pending_paths(&self) -> Vec<String> {
        self.pending.iter().map(|a| a.path.clone()).collect()
    }

    /// Leave chat search mode and drop the live highlight (Escape, or the
    /// session changing underneath).
    fn close_search(&mut self) {
        self.search.close();
        self.chat.set_search(None);
    }

    /// Leave chat search mode on a session change: also drop the remembered
    /// needle text so the next `/search` starts clean.
    fn reset_search(&mut self) {
        self.search.reset();
        self.chat.set_search(None);
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<SessionMessage> {
        if self.permission.open {
            return self
                .permission
                .map_event(key)
                .map(SessionMessage::Permission);
        }
        if self.question.open {
            return self.question.map_event(key).map(SessionMessage::Question);
        }
        if self.passphrase.open {
            return self
                .passphrase
                .map_event(key)
                .map(SessionMessage::Passphrase);
        }
        // The unstaged-files prompt is modal over the composer: it answers
        // stage/send/abort and nothing else.
        if self.unstaged.active() {
            return self.unstaged.map_event(key).map(SessionMessage::Unstaged);
        }
        // The guardrail prompt replaces the composer while it is up, so it owns
        // Enter/Esc and swallows the rest (like the permission prompt).
        if self.slash_guard.active() {
            return self
                .slash_guard
                .map_event(key)
                .map(SessionMessage::SlashGuard);
        }
        // The `/btw` side-question panel replaces the history pane and takes
        // the keyboard while it is open: Escape stops a running side question
        // (and closes the panel), scroll keys walk it, and every other key is
        // swallowed so the main composer behind it never sees input.
        if self.side.is_open() {
            return self.side.map_event(key).map(SessionMessage::Side);
        }
        // The subagent drawer is modal over the chat and composer: Escape (or
        // Ctrl+O again) closes it, scroll keys move its viewport, and every
        // other key is swallowed so the hidden composer never takes input.
        if self.chat.is_drawer_open() {
            if key.kind != KeyEventKind::Press {
                return None;
            }
            let mv = if self.keys.matches(KeyAction::ToggleDrawer, key) {
                DrawerMove::Close
            } else {
                match key.code {
                    KeyCode::Escape => DrawerMove::Close,
                    KeyCode::Up => DrawerMove::Up,
                    KeyCode::Down => DrawerMove::Down,
                    KeyCode::PageUp => DrawerMove::PageUp,
                    KeyCode::PageDown => DrawerMove::PageDown,
                    KeyCode::Char('b') if ctrl(key) => DrawerMove::PageUp,
                    KeyCode::Char('f') if ctrl(key) => DrawerMove::PageDown,
                    KeyCode::Char('d') if ctrl(key) => DrawerMove::HalfDown,
                    KeyCode::Char('u') if ctrl(key) => DrawerMove::HalfUp,
                    KeyCode::Char('v') if ctrl(key) => DrawerMove::HalfDown,
                    KeyCode::Char('v') if alt(key) => DrawerMove::HalfUp,
                    KeyCode::Char('k') => DrawerMove::Up,
                    KeyCode::Char('j') => DrawerMove::Down,
                    KeyCode::Char('g') => DrawerMove::Top,
                    KeyCode::Char('G') => DrawerMove::Bottom,
                    _ => DrawerMove::Swallow,
                }
            };
            return Some(SessionMessage::Chat(ChatMessage::Drawer(mv)));
        }
        // The search tooltip floats above the chat; while it is open keys
        // edit the needle (Escape exits) before anything underneath sees
        // them. Scroll keys fall through to the chat so matches can be
        // browsed while highlighting stays live.
        if self.search.is_open() {
            if let Some(m) = self.search.map_event(key) {
                return Some(SessionMessage::Search(m));
            }
            return match key.code {
                KeyCode::Up => Some(SessionMessage::Chat(ChatMessage::ScrollUp)),
                KeyCode::Down => Some(SessionMessage::Chat(ChatMessage::ScrollDown)),
                KeyCode::Char('n') if ctrl(key) => {
                    Some(SessionMessage::Chat(ChatMessage::ScrollDown))
                }
                KeyCode::Char('p') if ctrl(key) => {
                    Some(SessionMessage::Chat(ChatMessage::ScrollUp))
                }
                KeyCode::Char('v') if ctrl(key) => {
                    Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
                }
                KeyCode::Char('v') if alt(key) => {
                    Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageUp))
                }
                _ => Some(SessionMessage::Search(SearchMessage::Swallow)),
            };
        }
        // The bash popup floats above the chat; Escape dismisses it before
        // the event reaches anything underneath.
        if let Some(m) = self.bash.map_event(key) {
            return Some(SessionMessage::Bash(m));
        }
        if matches!(self.focus, Focus::Input)
            && self.slash.active()
            && let Some(m) = self.slash.map_event(key)
        {
            return Some(SessionMessage::Slash(m));
        }
        let chat_focused = matches!(self.focus, Focus::Chat(_));
        if key.kind == KeyEventKind::Press {
            if self.keys.matches(KeyAction::AttachClipboard, key) {
                return Some(SessionMessage::AttachClipboard);
            }
            if let Some(m) = self.sidebar.map_event(&self.keys, key) {
                return Some(SessionMessage::Sidebar(m));
            }
            if self.keys.matches(KeyAction::ToggleDrawer, key) {
                return Some(SessionMessage::Chat(
                    // A focused block is the target: a subagent opens its own
                    // drawer, anything else falls back to the newest subagent
                    // (or tool) in the chat.
                    match self.focused_block() {
                        Some(addr) => ChatMessage::OpenSubagent { addr },
                        None => ChatMessage::ToggleLastTool,
                    },
                ));
            }
            if self.keys.matches(KeyAction::RecallSteered, key) {
                return Some(SessionMessage::RecallSteered { stacked: false });
            }
            if self.keys.matches(KeyAction::RecallSteeredStack, key) {
                return Some(SessionMessage::RecallSteered { stacked: true });
            }
        }
        if ctrl(key) {
            return match key.code {
                KeyCode::Char('n') => {
                    if !chat_focused && self.input.wants_recall_down() {
                        Some(SessionMessage::Text(TextAreaMessage::CursorDown))
                    } else {
                        Some(SessionMessage::Chat(ChatMessage::ScrollDown))
                    }
                }
                KeyCode::Char('p') => {
                    if !chat_focused && self.input.wants_recall_up() {
                        Some(SessionMessage::Text(TextAreaMessage::CursorUp))
                    } else {
                        Some(SessionMessage::Chat(ChatMessage::ScrollUp))
                    }
                }
                // Emacs `C-v`: half a screen toward the end of the history.
                KeyCode::Char('v') => Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown)),
                // Vim-style scrolling while the chat holds focus: `C-d`/`C-u`
                // half a page, `C-f`/`C-b` a full page.
                KeyCode::Char('d') if chat_focused => {
                    Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
                }
                KeyCode::Char('u') if chat_focused => {
                    Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageUp))
                }
                KeyCode::Char('f') if chat_focused => {
                    Some(SessionMessage::Chat(ChatMessage::ScrollPageDown))
                }
                KeyCode::Char('b') if chat_focused => {
                    Some(SessionMessage::Chat(ChatMessage::ScrollPageUp))
                }
                _ if chat_focused => None,
                _ => self.input.map_event(key).map(SessionMessage::Text),
            };
        }
        if alt(key) {
            return match key.code {
                // Emacs `M-v`: half a screen back toward the start.
                KeyCode::Char('v') => Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageUp)),
                _ if chat_focused => None,
                _ => self.input.map_event(key).map(SessionMessage::Text),
            };
        }
        if chat_focused {
            if key.kind != KeyEventKind::Press {
                return None;
            }
            return match key.code {
                KeyCode::Up => Some(SessionMessage::Focus(FocusMessage::PrevBlock)),
                KeyCode::Down => Some(SessionMessage::Focus(FocusMessage::NextBlock)),
                // Vim-style motion: j/k step blocks like Down/Up, g/G jump to
                // the ends of the chat.
                KeyCode::Char('j') => Some(SessionMessage::Focus(FocusMessage::NextBlock)),
                KeyCode::Char('k') => Some(SessionMessage::Focus(FocusMessage::PrevBlock)),
                KeyCode::Char('g') => Some(SessionMessage::Focus(FocusMessage::FirstBlock)),
                KeyCode::Char('G') => Some(SessionMessage::Focus(FocusMessage::LastBlock)),
                KeyCode::PageDown => Some(SessionMessage::Chat(ChatMessage::ScrollPageDown)),
                KeyCode::PageUp => Some(SessionMessage::Chat(ChatMessage::ScrollPageUp)),
                KeyCode::Enter => Some(SessionMessage::Focus(FocusMessage::ToggleFocused)),
                KeyCode::Escape | KeyCode::Tab | KeyCode::BackTab => {
                    Some(SessionMessage::Focus(FocusMessage::Input))
                }
                _ => None,
            };
        }
        match key.code {
            KeyCode::Up if self.input_is_multiline() || self.input.wants_recall_up() => {
                self.input.map_event(key).map(SessionMessage::Text)
            }
            KeyCode::Down if self.input_is_multiline() || self.input.wants_recall_down() => {
                self.input.map_event(key).map(SessionMessage::Text)
            }
            KeyCode::Up => Some(SessionMessage::Chat(ChatMessage::ScrollUp)),
            KeyCode::Down => Some(SessionMessage::Chat(ChatMessage::ScrollDown)),
            KeyCode::Tab | KeyCode::BackTab if key.kind == KeyEventKind::Press => {
                Some(SessionMessage::Focus(FocusMessage::Chat))
            }
            KeyCode::Escape if key.kind == KeyEventKind::Press => {
                if self.chat.is_streaming()
                    && self
                        .last_escape
                        .is_some_and(|at| at.elapsed() <= DOUBLE_ESCAPE_WINDOW)
                {
                    return Some(SessionMessage::CancelRequested);
                }
                Some(SessionMessage::EscapePressed)
            }
            _ => self.input.map_event(key).map(SessionMessage::Text),
        }
    }

    fn input_is_multiline(&self) -> bool {
        let width = self.input.width.get().max(1);
        let inner_w = width.saturating_sub(4).max(1);
        self.input.buffer.row_count(inner_w) > 1
    }

    /// Bracketed-paste routing, mirroring `map_event`'s popup priority. A
    /// question popup captures the paste for its custom-answer field; search
    /// mode captures it for the needle; the bash popup and slash menu leave
    /// the paste to the input area. In the input area a paste that decodes to a
    /// single-line path shape — a dropped file, most likely — is handed to
    /// [`SessionMessage::PastedPath`], which attaches it only if it names a real
    /// file and pastes it as text otherwise.
    pub fn map_paste(&self, text: &str) -> Option<SessionMessage> {
        if self.permission.open {
            return None;
        }
        // The guardrail prompt is modal: a paste while it is up is swallowed
        // rather than landing in the composer behind it.
        if self.slash_guard.active() {
            return None;
        }
        if self.question.open {
            return Some(SessionMessage::Question(QuestionMessage::CustomPaste(
                text.to_string(),
            )));
        }
        if self.passphrase.open {
            return Some(SessionMessage::Passphrase(PassphraseMessage::Paste(
                text.to_string(),
            )));
        }
        if self.side.is_open() {
            return None;
        }
        if self.search.is_open() {
            return Some(SessionMessage::Search(SearchMessage::Paste(
                text.to_string(),
            )));
        }
        // While the slash menu is open the paste is a command argument
        // (`/export …`), never a dropped file: keep the plain text paste.
        if self.slash.active() {
            return Some(SessionMessage::Text(TextAreaMessage::Paste(
                text.to_string(),
            )));
        }
        match paste_path::classify(text) {
            Payload::Path(path) => Some(SessionMessage::PastedPath {
                text: text.to_string(),
                path,
            }),
            Payload::Text => Some(SessionMessage::Text(TextAreaMessage::Paste(
                text.to_string(),
            ))),
        }
    }

    fn sync_slash(&mut self) {
        let has_messages = self.chat.has_messages();
        self.slash
            .set_availability(CommandAction::UndoLastTurn, has_messages);
        self.slash
            .set_availability(CommandAction::Replay, has_messages);
        self.slash.set_availability(
            CommandAction::Compact,
            has_messages && !self.chat.is_streaming(),
        );
        self.slash
            .set_availability(CommandAction::OpenTree, self.session_id.is_some());
        self.slash
            .set_availability(CommandAction::OpenScenePicker, !self.chat.is_streaming());
        self.slash
            .set_availability(CommandAction::EditTitle, self.session_id.is_some());
        self.slash.set_availability(
            CommandAction::GenTitle,
            self.session_id.is_some() && self.chat.has_user_turn(),
        );
        self.slash
            .set_availability(CommandAction::Export, self.session_id.is_some());
        self.slash
            .set_availability(CommandAction::Images, self.chat.has_images());
        self.slash
            .set_availability(CommandAction::PeakTable, self.sidebar.has_peak_schedule());
        let buffer = self.input.buffer.value.clone();
        self.slash.sync(&buffer);
    }

    pub fn update(&mut self, msg: SessionMessage) -> Option<SessionEffect> {
        self.sync_slash();
        let effect = self.update_effect(msg);
        self.sync_compose();
        self.sync_input_style();
        effect
    }

    /// Push the composer's own paint state into the text area: whether it holds
    /// focus, and whether the prompt is in bash mode. Both are derived from the
    /// screen — the focus, and the prompt text — so they are refreshed after
    /// every message rather than threaded through the view.
    fn sync_input_style(&mut self) {
        self.input.update(TextAreaMessage::SetFocused(matches!(
            self.focus,
            Focus::Input
        )));
        self.input
            .update(TextAreaMessage::SetBashMode(self.is_bash_mode()));
    }

    /// Handle a composer submit: a bash-mode run, a builtin slash command, a
    /// custom command, a skill invocation, or the literal send.
    /// `slash_confirmed` marks the slash guardrail's "send anyway", so the
    /// submit is not held a second time. It deliberately says nothing about the
    /// unstaged-files prompt: that one guards the worktree, and a submit that
    /// has been confirmed past the *slash* guardrail still has to answer it.
    fn submit_prompt(&mut self, content: String, slash_confirmed: bool) -> Option<SessionEffect> {
        // A submit consumes the buffer and its pending attachments; capture the
        // paths before taking them. A guardrail trip puts the chips back, so an
        // aborted send leaves the attach strip untouched.
        let attachments: Vec<String> = self.pending.iter().map(|a| a.path.clone()).collect();
        let chips = std::mem::take(&mut self.pending);
        let probed = std::mem::take(&mut self.requested_probes);
        if let Some(raw) = content.strip_prefix('!') {
            let command = raw.trim().to_string();
            self.sync_slash();
            if command.is_empty() {
                return None;
            }
            return Some(SessionEffect::RunBash { command });
        }
        if let Some(cmd) = commands::parse_command(&content) {
            if cmd.action == CommandAction::Attach {
                // The dialog adds to the pending set, so a submit must hand the
                // chips back rather than consume them.
                self.pending = chips;
                self.requested_probes = probed;
                self.sync_slash();
                return Some(SessionEffect::OpenAttachFinder { dir: cmd.args });
            }
            if matches!(
                cmd.action,
                CommandAction::ManageAttachments | CommandAction::Btw
            ) {
                // A dialog over the strip, or a side question that leaves the
                // composer's attachments for the next main send: hand the chips
                // back instead of consuming them, and dispatch the action the
                // way a menu launch would.
                self.pending = chips;
                self.requested_probes = probed;
            }
            self.sync_slash();
            return Some(SessionEffect::RunCommand {
                action: CommandRef::Builtin(cmd.action),
                args: cmd.args,
            });
        }
        // A custom command: expand its template (the `{{arguments}}`
        // placeholder / trailing args) and send it, carrying the command's
        // `model` override for this turn. An unknown name falls through to
        // skill parsing and then to a literal send.
        match self.expand_custom(&content) {
            Ok(Some((expanded, model))) => {
                let effect = self.send_turn(expanded, attachments, model, Some(content));
                if effect.is_none() {
                    self.pending = chips;
                    self.requested_probes = probed;
                }
                self.sync_slash();
                return effect;
            }
            Ok(None) => {}
            Err(error) => {
                self.error = Some(error);
                self.sync_slash();
                return None;
            }
        }
        let expanded = match self.expand_skill(&content) {
            Ok(Some(expanded)) => expanded,
            Ok(None) => {
                // Guardrail: the submit opened with the skill trigger yet matched
                // no command, so it is probably a typo'd invocation rather than
                // prose. Hold it for confirmation instead of sending it. (A
                // leading `/` is not held: an absolute path opens with it.)
                if !slash_confirmed && commands::holds_for_confirmation(&content) {
                    self.slash_guard.hold(content);
                    self.pending = chips;
                    self.requested_probes = probed;
                    self.sync_slash();
                    return None;
                }
                commands::unescape(&content).to_string()
            }
            Err(error) => {
                self.error = Some(error);
                self.sync_slash();
                return None;
            }
        };
        // Display of the user prompt is event-driven: the core's `TurnStarted`
        // decides whether this begins a turn or gets steered behind a busy
        // agent.
        let effect = self.send_turn(expanded, attachments, None, Some(content));
        if effect.is_none() {
            self.pending = chips;
            self.requested_probes = probed;
        }
        self.sync_slash();
        effect
    }

    /// Start a user turn, or hold it behind the unstaged-files prompt when the
    /// workspace's worktree has changes that are not staged.
    ///
    /// Every model-bound prompt ends up here — a composer submit (literal, a
    /// skill's expansion, a custom command typed or launched from the Ctrl+M
    /// menu) — so no path can start a turn against a dirty worktree unaware.
    /// `draft` is the composer text the send came from, for the prompt's abort
    /// and for prompt history; `None` for a menu launch, which has neither.
    fn send_turn(
        &mut self,
        content: String,
        attachments: Vec<String>,
        model: Option<String>,
        draft: Option<String>,
    ) -> Option<SessionEffect> {
        if let Some(files) = self.unstaged_files() {
            self.unstaged.hold(
                PendingSend {
                    content,
                    attachments,
                    model,
                    draft,
                },
                files,
            );
            return None;
        }
        if let Some(draft) = &draft {
            self.input.remember_sent(draft);
        }
        Some(send_message_effect(content, attachments, model))
    }

    /// The worktree entries the unstaged-files prompt would warn about, or
    /// `None` when there is nothing to warn about: no workspace, not a git
    /// worktree, a clean worktree, a busy agent (the core steers those submits
    /// instead of starting a turn), or the prompt already up.
    fn unstaged_files(&self) -> Option<Vec<git_status::UnstagedFile>> {
        if self.is_busy() || self.unstaged.active() {
            return None;
        }
        let path = self.sidebar.workspace_path();
        if path.as_os_str().is_empty() {
            return None;
        }
        let files = git_status::unstaged(path);
        (!files.is_empty()).then_some(files)
    }

    /// Resolve the unstaged-files prompt: run the chosen worktree action, then
    /// dispatch the held turn exactly as it would have been sent, or drop it and
    /// hand the draft back to the composer.
    fn handle_unstaged(&mut self, msg: UnstagedMessage) -> Option<SessionEffect> {
        let send = self.unstaged.take()?;
        match msg {
            UnstagedMessage::Abort => {
                // Hand the draft back to the composer; its attachment chips
                // never left the strip.
                if let Some(draft) = send.draft {
                    self.input.buffer.set(&draft);
                }
                self.sync_slash();
                None
            }
            UnstagedMessage::Continue => Some(self.dispatch_turn(send)),
            UnstagedMessage::Stage => {
                let path = self.sidebar.workspace_path().to_path_buf();
                match git_status::stage_all(&path) {
                    Ok(()) => Some(self.dispatch_turn(send)),
                    // The worktree is untouched, so keep the draft instead of
                    // sending it, and report why in the footer.
                    Err(error) => {
                        if let Some(draft) = send.draft {
                            self.input.buffer.set(&draft);
                        }
                        self.error = Some(error);
                        self.sync_slash();
                        None
                    }
                }
            }
        }
    }

    /// Send a turn the unstaged-files prompt held, now that it has its answer.
    /// The prompt is the last thing between the submit and the core, so the
    /// chips it carried leave the strip here.
    fn dispatch_turn(&mut self, send: PendingSend) -> SessionEffect {
        if let Some(draft) = &send.draft {
            self.input.remember_sent(draft);
        }
        self.clear_pending();
        self.sync_slash();
        SessionEffect::SendMessage {
            content: send.content,
            attachments: send.attachments,
            model: send.model,
        }
    }

    /// The update body proper; `update` wraps it with the compose-side sync
    /// (`sync_slash` + `sync_pending`) so effects from both survive.
    fn update_effect(&mut self, msg: SessionMessage) -> Option<SessionEffect> {
        match msg {
            SessionMessage::Text(m) => {
                self.focus = Focus::Input;
                if let Some(TextAreaEffect::Submit { content }) = self.input.update(m) {
                    return self.submit_prompt(content, false);
                }
                self.sync_slash();
                None
            }
            SessionMessage::Focus(msg) => {
                self.handle_focus(msg);
                None
            }
            SessionMessage::Chat(msg) => {
                self.observe_chat(&msg);
                let reset_focus = matches!(
                    &msg,
                    ChatMessage::Load { .. } | ChatMessage::Forked { .. } | ChatMessage::Reset
                );
                self.chat.update(msg);
                if reset_focus
                    || matches!(self.focus, Focus::Chat(addr) if !self.chat.has_block(addr))
                {
                    self.focus = Focus::Input;
                }
                if let Some((turn, slot)) = self.chat.take_media_open()
                    && let Some((_, item)) = self.chat.image_hit_item(turn, slot)
                {
                    let items = self.chat.image_inventory();
                    return Some(SessionEffect::OpenMediaViewer {
                        items,
                        selected: Some(item.0),
                    });
                }
                self.drain_media()
            }
            SessionMessage::Mouse { kind, column, row } => {
                self.chat.update(ChatMessage::Pointer { column, row });
                self.handle_mouse(kind, column, row)
            }
            SessionMessage::Wheel { up, column, row } => {
                if self.side.is_open() {
                    self.side.wheel(up);
                    return None;
                }
                self.chat.update(ChatMessage::Pointer { column, row });
                if self.chat.is_drawer_open() {
                    self.chat.update(ChatMessage::Drawer(if up {
                        DrawerMove::WheelUp
                    } else {
                        DrawerMove::WheelDown
                    }));
                    return None;
                }
                let input_area = self.input_area.get();
                let history_area = self.history_area.get();
                let over_popup = self
                    .bash
                    .rect_for(history_area, input_area)
                    .is_some_and(|rect| rect.contains(ratatui::layout::Position::new(column, row)));
                if over_popup {
                    self.bash.update(if up {
                        BashMessage::ScrollUp
                    } else {
                        BashMessage::ScrollDown
                    });
                } else {
                    self.chat.update(ChatMessage::Wheel { up, column, row });
                }
                None
            }
            SessionMessage::Hover { column, row } => {
                if self.side.is_open() {
                    return None;
                }
                self.chat.update(ChatMessage::Pointer { column, row });
                None
            }
            SessionMessage::CopySelection => {
                if let Some(text) = self.input.buffer.selected_text() {
                    return Some(SessionEffect::CopyToClipboard { text });
                }
                if let Some(text) = self.chat.selected_text() {
                    return Some(SessionEffect::CopyToClipboard { text });
                }
                None
            }
            SessionMessage::CutSelection => {
                if let Some(text) = self.input.buffer.selected_text() {
                    self.input.buffer.delete_selection();
                    return Some(SessionEffect::CopyToClipboard { text });
                }
                None
            }
            SessionMessage::Bash(m) => {
                self.bash.update(m);
                None
            }
            SessionMessage::SideQuestion(event) => {
                self.side.update(event);
                None
            }
            SessionMessage::Side(m) => match self.side.update_key(m) {
                Some(side_question::SideQuestionEffect::Cancel)
                | Some(side_question::SideQuestionEffect::Close) => {
                    Some(SessionEffect::CloseSideQuestionTab)
                }
                None => None,
            },
            SessionMessage::Search(SearchMessage::Exit) => {
                self.close_search();
                None
            }
            SessionMessage::Search(m) => {
                if self.search.update(m) {
                    self.chat.set_search(self.search.needle());
                }
                None
            }
            SessionMessage::Sidebar(m) => {
                self.sidebar.update(m);
                None
            }
            SessionMessage::SetCopyOnSelect { enabled } => {
                self.copy_on_select = enabled;
                None
            }
            SessionMessage::SetKeyMap { keys } => {
                self.keys = keys;
                None
            }
            SessionMessage::Slash(m) => match m {
                SlashMessage::Next => {
                    self.slash.next();
                    None
                }
                SlashMessage::Prev => {
                    self.slash.prev();
                    None
                }
                SlashMessage::Complete => {
                    if let Some(action) = self.slash.selected_action() {
                        let text =
                            format!("{}{} ", self.slash.trigger_char(), action.slash_alias());
                        self.input.buffer.set(&text);
                    }
                    self.sync_slash();
                    None
                }
                SlashMessage::Run => {
                    if let Some(action) = self.slash.selected_action() {
                        self.input.buffer.clear();
                        // `/attach` adds to the pending set and
                        // `/manage-attachments` edits it, so a menu launch of
                        // either must not drop the chips already attached.
                        if !matches!(
                            action,
                            CommandRef::Builtin(
                                CommandAction::Attach
                                    | CommandAction::ManageAttachments
                                    | CommandAction::Btw
                            )
                        ) {
                            self.clear_pending();
                        }
                        self.sync_slash();
                        return self.run_command_ref(action);
                    }
                    None
                }
                SlashMessage::Dismiss => {
                    self.slash.dismiss();
                    None
                }
            },
            SessionMessage::SlashGuard(SlashGuardMessage::Send) => {
                // Send anyway: run the held text through the normal submit path
                // with the guardrail explicitly satisfied, so it lands as the
                // literal send the guard intercepted.
                let content = self.slash_guard.take()?;
                self.submit_prompt(content, true)
            }
            SessionMessage::SlashGuard(SlashGuardMessage::Edit) => {
                // Abort the send: hand the text back to the composer (its
                // pending attachments never left the strip) and keep editing.
                if let Some(content) = self.slash_guard.take() {
                    self.input.buffer.set(&content);
                    self.sync_slash();
                }
                None
            }
            SessionMessage::Unstaged(m) => self.handle_unstaged(m),
            SessionMessage::AttachmentsProbed { token, items } => {
                if token == self.pending_token {
                    for (path, probe) in self.requested_probes.iter().zip(items) {
                        if let Some(attachment) = self.pending.iter_mut().find(|a| &a.path == path)
                        {
                            attachment.probe = Some(probe);
                        }
                    }
                }
                None
            }
            SessionMessage::PastedPath { text, path } => {
                // Only a real file becomes an attachment. The shape check
                // cannot tell a dropped file from a pasted directory path
                // (`/tmp/shots`) or one that is no longer there, and the
                // filesystem is the only authority on that — so a payload that
                // names no file was ordinary text all along.
                let root = std::env::current_dir().unwrap_or_default();
                if shuvarie_core::attachments::is_attachable_file(&root, &path) {
                    return self.update_effect(SessionMessage::Attach { path });
                }
                self.input.update(TextAreaMessage::Paste(text));
                None
            }
            SessionMessage::Attach { path } => {
                self.push_pending(path, PendingOrigin::Dropped, None);
                None
            }
            SessionMessage::ClipboardAttached { path, probe } => {
                self.push_pending(path, PendingOrigin::Dropped, Some(probe));
                None
            }
            SessionMessage::AttachClipboard => Some(SessionEffect::AttachClipboard),
            SessionMessage::OpenMediaViewer { sha } => {
                let items = self.chat.image_inventory();
                if items.is_empty() {
                    self.status = Some("No images attached in this session".into());
                    return None;
                }
                Some(SessionEffect::OpenMediaViewer {
                    items,
                    selected: sha,
                })
            }
            SessionMessage::CancelRequested => {
                if self.chat.is_streaming() {
                    self.last_escape = None;
                    return Some(SessionEffect::CancelStream);
                }
                None
            }
            SessionMessage::EscapePressed => {
                if self.chat.is_streaming() {
                    self.last_escape = Some(Instant::now());
                }
                None
            }
            SessionMessage::ShowError { error } => {
                // End a manual-compaction wait: the command's busy window
                // ("Compacting context..."/"Resuming after compaction...")
                // has no stream behind it, so an error is the only exit
                // besides the compacted reload. Live turns never report
                // through ShowError — they use StreamError, which owns its
                // own busy transition.
                if matches!(
                    self.status.as_deref(),
                    Some(COMPACTING_STATUS) | Some(COMPACT_RESUME_STATUS)
                ) {
                    self.busy_kind = BusyKind::Idle;
                    self.status = None;
                }
                self.error = Some(error);
                None
            }
            SessionMessage::ClearError => {
                self.error = None;
                None
            }
            SessionMessage::ShowStatus { status } => {
                self.status = Some(status);
                None
            }
            SessionMessage::SetSkills { skills } => {
                self.skills = skills;
                None
            }
            SessionMessage::SetCustomCommands { commands } => {
                self.custom_commands = commands.clone();
                self.slash.set_custom_commands(&commands);
                None
            }
            SessionMessage::RunCustomCommand { name } => self.run_custom(&name, None),
            SessionMessage::UsageUpdate {
                usage,
                cost,
                context_tokens,
            } => {
                self.sidebar.update(SidebarMessage::UpdateUsage {
                    usage,
                    cost,
                    context_tokens,
                });
                None
            }
            SessionMessage::UsageSnapshot { usage, cost } => {
                self.sidebar
                    .update(SidebarMessage::SetUsage { usage, cost });
                None
            }
            SessionMessage::UpdateConfig {
                provider,
                model,
                model_display,
                variant,
                context_length,
                peaks,
            } => {
                self.provider = provider;
                self.model = model;
                self.model_display = model_display;
                self.variant = variant;
                self.sidebar.update(SidebarMessage::UpdateConfig {
                    context_length,
                    peaks,
                });
                None
            }
            SessionMessage::QuestionAsked { id, questions } => {
                self.question.open(id, questions);
                self.busy_kind = BusyKind::Waiting;
                self.status = Some("Waiting for answer...".to_string());
                None
            }
            SessionMessage::PermissionRequested {
                id,
                description,
                allow_session,
                allow_dir,
            } => {
                self.permission
                    .open(id, description, allow_session, allow_dir);
                // A side-question tool can ask for permission while the main
                // turn is idle; that ask must not arm the main busy row.
                if self.chat.is_streaming() || self.is_busy() {
                    self.busy_kind = BusyKind::Waiting;
                    self.status = Some("Waiting for permission...".to_string());
                }
                None
            }
            SessionMessage::Permission(m) => {
                if let Some(effect) = self.permission.update(m) {
                    match effect {
                        PermissionEffect::Decide { id, decision } => {
                            if self.permission.open {
                                // Another queued ask took the prompt: keep
                                // waiting on it instead of arming the tool row.
                                if self.chat.is_streaming() || self.is_busy() {
                                    self.busy_kind = BusyKind::Waiting;
                                    self.status = Some("Waiting for permission...".to_string());
                                }
                            } else if self.chat.is_streaming() || self.is_busy() {
                                self.busy_kind = BusyKind::Tool;
                                self.status = Some("Calling tool".to_string());
                            } else {
                                self.busy_kind = BusyKind::Idle;
                                self.status = None;
                            }
                            return Some(SessionEffect::PermissionDecide { id, decision });
                        }
                    }
                }
                None
            }
            SessionMessage::PassphraseRequested {
                id,
                prompt,
                command,
                attempt,
                max_attempts,
            } => {
                self.passphrase
                    .open(id, prompt, command, attempt, max_attempts);
                // A tool call inside a turn leaves the turn busy; a bash-mode
                // command runs while the screen is idle, and must not leave a
                // spinner behind once the prompt is answered.
                if self.chat.is_streaming() || self.is_busy() {
                    self.busy_kind = BusyKind::Waiting;
                    self.status = Some("Waiting for GPG passphrase...".to_string());
                }
                None
            }
            SessionMessage::Passphrase(m) => {
                if let Some(effect) = self.passphrase.update(m) {
                    match effect {
                        PassphraseEffect::Answer { id, passphrase } => {
                            if self.passphrase.open {
                                self.busy_kind = BusyKind::Waiting;
                                self.status = Some("Waiting for GPG passphrase...".to_string());
                            } else if self.chat.is_streaming() {
                                self.busy_kind = BusyKind::Tool;
                                self.status = Some("Calling tool".to_string());
                            } else {
                                self.busy_kind = BusyKind::Idle;
                                self.status = None;
                            }
                            return Some(SessionEffect::PassphraseAnswer { id, passphrase });
                        }
                    }
                }
                None
            }
            SessionMessage::Question(m) => {
                if let Some(effect) = self.question.update(m) {
                    match effect {
                        QuestionEffect::Answer { id, answers } => {
                            self.question.close();
                            // Dismissing the popup mid-stream doubles as an
                            // interrupt: `CancelStream` settles the pending
                            // question the same way the core's own cancel path
                            // does (it drops the responder, so the awaiting tool
                            // still reports the dismissal) *and* cuts the
                            // running turn, so Escape backs out of a blocked
                            // question without leaving the model to carry on.
                            if answers.is_none() && self.chat.is_streaming() {
                                self.last_escape = None;
                                return Some(SessionEffect::CancelStream);
                            }
                            self.busy_kind = BusyKind::Tool;
                            self.status = Some("Calling tool: question".to_string());
                            return Some(SessionEffect::AnswerQuestion { id, answers });
                        }
                    }
                }
                None
            }
            SessionMessage::RetryScheduled {
                reason,
                message,
                attempt,
                max_attempts,
                delay_ms,
            } => {
                // The attempt was cut: its still-running tool calls are not
                // part of the turn (the retry re-issues them), so the live
                // turn drops their blocks. The partial text and reasoning stay
                // — they are the reply the retry continues.
                self.chat.update(ChatMessage::AttemptCut);
                self.retry = Some(RetryWait::new(
                    reason,
                    &message,
                    attempt,
                    max_attempts,
                    std::time::Instant::now() + std::time::Duration::from_millis(delay_ms),
                ));
                self.busy_kind = BusyKind::Waiting;
                self.status = None;
                None
            }
            SessionMessage::CompactionStarted => {
                self.busy_kind = BusyKind::Waiting;
                self.status = Some(COMPACTING_STATUS.to_string());
                self.retry = None;
                // The sidebar's latest-request metrics stay put. A successful
                // compact reseeds them from the reloaded session
                // (`SessionCompacted`) — which restores the kept tail's last
                // request, the same measurement the anchor already held — and
                // a failed or no-op compaction leaves the conversation
                // unchanged, so blanking here would only lose the metrics
                // until the next completed response. They can overstate the
                // post-compaction occupancy until the next request reports.
                None
            }
            SessionMessage::CompactionFinished => {
                self.busy_kind = BusyKind::Generating;
                self.status = Some(COMPACT_RESUME_STATUS.to_string());
                self.retry = None;
                None
            }
            // A notice lands between `CompactionStarted` and
            // `CompactionFinished`, so it replaces the busy line with what went
            // wrong rather than clearing it: the summarizer call is still the
            // next thing to happen.
            SessionMessage::CompactionNotice { text } => {
                self.status = Some(text);
                None
            }
            SessionMessage::SessionCompacted { session } => {
                let usage = session.usage();
                let cost = session.cost;
                self.retry = None;
                self.last_escape = None;
                self.reset_search();
                self.busy_kind = BusyKind::Idle;
                self.status = Some("Context compacted".to_string());
                self.models_used = session.models_used.clone();
                self.sidebar
                    .update(SidebarMessage::SetUsage { usage, cost });
                self.sidebar.update(SidebarMessage::SetContextRequest {
                    usage: session.last_usage,
                });
                self.sync_todos(shuvarie_core::tools::todos::replay_board(
                    &session.tool_records,
                ));
                self.chat.update(ChatMessage::Forked { session });
                None
            }
            SessionMessage::ModelsUsed { session_id, models } => {
                if self.session_id == Some(session_id) {
                    self.models_used = models;
                }
                None
            }
            SessionMessage::Reset => {
                self.chat.update(ChatMessage::Reset);
                self.side.reset();
                self.reset_search();
                self.busy_kind = BusyKind::Idle;
                self.status = None;
                self.retry = None;
                self.last_escape = None;
                self.session_id = None;
                self.session_title = None;
                self.models_used.clear();
                self.permission.close();
                self.passphrase.close();
                self.sidebar.update(SidebarMessage::SetUsage {
                    usage: TokenUsage::default(),
                    cost: 0.0,
                });
                self.sidebar
                    .update(SidebarMessage::SetContextRequest { usage: None });
                self.sync_todos(shuvarie_core::tools::todos::TodoBoard::default());
                None
            }
            SessionMessage::Loaded { id, title, session } => {
                let usage = session.usage();
                let cost = session.cost;
                self.side.reset();
                self.session_id = Some(id);
                self.session_title = Some(title);
                self.status = None;
                self.retry = None;
                self.last_escape = None;
                self.reset_search();
                self.models_used = session.models_used.clone();
                self.permission.close();
                self.passphrase.close();
                self.sidebar
                    .update(SidebarMessage::SetUsage { usage, cost });
                self.sidebar.update(SidebarMessage::SetContextRequest {
                    usage: session.last_usage,
                });
                self.sync_todos(shuvarie_core::tools::todos::replay_board(
                    &session.tool_records,
                ));
                self.chat.update(ChatMessage::Load { session });
                None
            }
            SessionMessage::Forked { session, prompt } => {
                let usage = session.usage();
                let cost = session.cost;
                self.side.reset();
                self.retry = None;
                self.last_escape = None;
                self.reset_search();
                self.models_used = session.models_used.clone();
                if prompt.is_some() {
                    self.busy_kind = BusyKind::Idle;
                    self.status = None;
                }
                self.sidebar
                    .update(SidebarMessage::SetUsage { usage, cost });
                self.sidebar.update(SidebarMessage::SetContextRequest {
                    usage: session.last_usage,
                });
                self.sync_todos(shuvarie_core::tools::todos::replay_board(
                    &session.tool_records,
                ));
                self.chat.update(ChatMessage::Forked { session });
                if let Some(prompt) = prompt {
                    self.input.stash_draft();
                    self.input.buffer.set(&prompt);
                    self.sync_slash();
                }
                None
            }
            SessionMessage::TurnStarted {
                content,
                attachments,
                steered,
            } => {
                if steered {
                    self.chat.update(ChatMessage::SteeredDispatched);
                }
                let turn_message = ChatMessage::BeginUserTurn {
                    content,
                    attachments: attachments.clone(),
                };
                self.observe_chat(&turn_message);
                self.chat.update(turn_message);
                let media = self.drain_media();
                self.busy_kind = BusyKind::Initializing;
                self.status = Some(INITIALIZING_STATUS.to_string());
                self.retry = None;
                self.last_escape = None;
                self.sync_slash();
                media
            }
            SessionMessage::RecallSteered { stacked } => {
                Some(SessionEffect::RecallSteered { stacked })
            }
            SessionMessage::SteeredRecalled { stacked, content } => {
                let content = content?;
                self.chat.update(ChatMessage::SteeredRecalled);
                if stacked && !self.input.is_empty() {
                    let existing = self.input.buffer.value.clone();
                    self.input.buffer.set(&format!("{content}\n\n{existing}"));
                } else {
                    self.input.stash_draft();
                    self.input.buffer.set(&content);
                }
                self.sync_slash();
                None
            }
            SessionMessage::SpinnerUpdate => {
                self.chat.update(ChatMessage::SpinnerUpdate);
                self.side.spinner_tick();
                self.sidebar.update(SidebarMessage::SpinnerUpdate);
                None
            }
            SessionMessage::ScrollbarTick => {
                if self.side.is_open() {
                    self.side.scrollbar_tick();
                } else {
                    self.chat.update(ChatMessage::ScrollbarTick);
                }
                None
            }
            SessionMessage::PeakTick => {
                self.sidebar.update(SidebarMessage::PeakTick);
                None
            }
            SessionMessage::ThemeChanged => {
                self.chat.update(ChatMessage::ThemeChanged);
                self.side.theme_changed();
                self.sidebar.update(SidebarMessage::ThemeChanged);
                None
            }
        }
    }

    /// Apply a focus-shift request from the key map. Moving focus to a block
    /// also scrolls the chat until the block is fully in the viewport.
    fn handle_focus(&mut self, msg: FocusMessage) {
        match msg {
            FocusMessage::Input => self.focus = Focus::Input,
            FocusMessage::Chat => {
                if let Some(addr) = self.chat.focus_last_block() {
                    self.focus = Focus::Chat(addr);
                    self.chat.scroll_to_block(addr);
                }
            }
            FocusMessage::PrevBlock => {
                if let Focus::Chat(addr) = self.focus
                    && let Some(prev) = self.chat.focus_prev_block(addr)
                {
                    self.focus = Focus::Chat(prev);
                    self.chat.scroll_to_block(prev);
                }
            }
            FocusMessage::NextBlock => {
                if let Focus::Chat(addr) = self.focus {
                    match self.chat.focus_next_block(addr) {
                        Some(next) => {
                            self.focus = Focus::Chat(next);
                            self.chat.scroll_to_block(next);
                        }
                        None => self.focus = Focus::Input,
                    }
                }
            }
            FocusMessage::FirstBlock => {
                if let Focus::Chat(_) = self.focus
                    && let Some(first) = self.chat.focus_first_block()
                {
                    self.focus = Focus::Chat(first);
                    self.chat.scroll_to_block(first);
                }
            }
            FocusMessage::LastBlock => {
                if let Focus::Chat(_) = self.focus
                    && let Some(last) = self.chat.focus_last_block()
                {
                    self.focus = Focus::Chat(last);
                    self.chat.scroll_to_block(last);
                }
            }
            FocusMessage::ToggleFocused => {
                if let Focus::Chat(addr) = self.focus {
                    self.chat.toggle_focused(addr);
                    self.chat.scroll_to_block(addr);
                }
            }
        }
    }

    fn focused_block(&self) -> Option<BlockAddr> {
        match self.focus {
            Focus::Chat(addr) => Some(addr),
            Focus::Input => None,
        }
    }

    /// Mirror the streaming lifecycle onto the screen's busy/status row while
    /// the chat model owns the rendering-side state.
    fn observe_chat(&mut self, msg: &ChatMessage) {
        match msg {
            ChatMessage::TokenReceived { .. } => {
                self.busy_kind = BusyKind::Generating;
                self.status = Some("Yappin'...".to_string());
                self.retry = None;
            }
            ChatMessage::ReasoningReceived { .. } => {
                self.busy_kind = BusyKind::Generating;
                self.status = Some("Thinking...".to_string());
                self.retry = None;
            }
            ChatMessage::ToolStarted { name, waiting, .. } => {
                self.busy_kind = BusyKind::Tool;
                // Only a call that is really running names the status row: a
                // queued one would claim a tool the model has not reached yet.
                if !waiting {
                    self.status = Some(format!("Calling tool: {name}"));
                }
                self.retry = None;
            }
            ChatMessage::ToolRunning {
                name,
                parent,
                call_id: _,
            } => {
                self.busy_kind = BusyKind::Tool;
                // A subagent spawn reports itself rather than claiming a tool
                // called `subagent`; an inner call is not the status row's.
                if parent.is_none() {
                    self.status = Some(if name == shuvarie_llm::SUBAGENT_TOOL_NAME {
                        "Spawning subagent...".to_string()
                    } else {
                        format!("Calling tool: {name}")
                    });
                }
                self.retry = None;
            }
            ChatMessage::SubagentStarted {
                instruction,
                waiting,
                ..
            } => {
                self.busy_kind = BusyKind::Tool;
                if !waiting {
                    self.status = Some(format!("Spawning subagent: {}", preview(instruction)));
                }
                self.retry = None;
            }
            ChatMessage::SubagentFinished { .. } => {
                self.status = None;
            }
            ChatMessage::ToolFinished {
                name, ok, output, ..
            } => {
                self.status = None;
                if name == "todo" && *ok {
                    self.sync_todo_output(output);
                }
            }
            ChatMessage::StreamDone => {
                self.busy_kind = BusyKind::Idle;
                self.status = None;
                self.retry = None;
                self.last_escape = None;
                self.passphrase.close();
            }
            ChatMessage::StreamError { error } => {
                self.busy_kind = BusyKind::Idle;
                self.status = Some(format!("error: {error}"));
                self.retry = None;
                self.last_escape = None;
                self.passphrase.close();
            }
            ChatMessage::StreamCancelled => {
                self.busy_kind = BusyKind::Idle;
                self.status = None;
                self.retry = None;
                self.last_escape = None;
                self.permission.close();
                self.question.close();
                self.passphrase.close();
            }
            _ => {}
        }
    }

    /// Apply a board: sidebar counts plus the working-items strip (the current
    /// chapter's in-progress items, shown under the title bar). Both follow the
    /// current chapter, so switching chapters moves them.
    fn sync_todos(&mut self, board: shuvarie_core::tools::todos::TodoBoard) {
        let items = board.current_items();
        let (done, total) = shuvarie_core::tools::todos::done_total(items);
        self.sidebar
            .update(SidebarMessage::SetTodos { done, total });
        self.working_todos = items
            .iter()
            .filter(|item| item.status == shuvarie_core::tools::todos::TodoStatus::InProgress)
            .cloned()
            .collect();
        self.todo_board = board;
    }

    /// The session's current todo chapter — what the `/todo` popup snapshots
    /// at open, replayed from the session's `todo` tool records.
    pub fn todo_chapter(&self) -> &shuvarie_core::tools::todos::TodoChapter {
        self.todo_board.current()
    }

    /// Fold a finished `todo` tool call's output into the board. A successful
    /// call renders the chapter it left current, header and item rows alike;
    /// the `chapters` overview and failed calls render neither, so they leave
    /// the snapshot alone.
    fn sync_todo_output(&mut self, output: &str) {
        use shuvarie_core::tools::todos::{TodoChapter, parse_chapter, parse_items};
        let Some(chapter) = parse_chapter(output) else {
            return;
        };
        let mut board = self.todo_board.clone();
        board.absorb(TodoChapter {
            id: chapter.id,
            title: chapter.title,
            items: parse_items(output).unwrap_or_default(),
        });
        self.sync_todos(board);
    }

    /// Route a left-button mouse event by zone: the input area feeds the
    /// text area, the bash popup swallows (its content is display-only),
    /// everything else inside the chat pane goes to the chat model.
    fn handle_mouse(&mut self, kind: MouseKind, column: u16, row: u16) -> Option<SessionEffect> {
        if self.chat.is_drawer_open() {
            // The drawer covers the chat: a click lands on nothing behind it.
            return None;
        }
        if self.side.is_open() {
            // The side-question panel covers the history pane: clicks behind
            // it land on nothing.
            return None;
        }
        let input_area = self.input_area.get();
        if input_area.contains(ratatui::layout::Position::new(column, row)) {
            if !self.question.open && !self.permission.open && !self.passphrase.open {
                if matches!(kind, MouseKind::Down) {
                    self.focus = Focus::Input;
                }
                let msg = match kind {
                    MouseKind::Down => TextAreaMessage::MouseDown { column, row },
                    MouseKind::Drag => TextAreaMessage::MouseDrag { column, row },
                    MouseKind::Up => TextAreaMessage::MouseUp,
                };
                self.input.update(msg);
            }
            // A press started on the chat scrollbar must not keep repeating
            // when the release or a fresh press lands over the composer.
            if !matches!(kind, MouseKind::Drag) {
                self.chat.update(ChatMessage::ScrollbarCancel);
            }
            return None;
        }
        let history_area = self.history_area.get();
        if let Some(popup) = self.bash.rect_for(history_area, input_area)
            && popup.contains(ratatui::layout::Position::new(column, row))
        {
            if !matches!(kind, MouseKind::Drag) {
                self.chat.update(ChatMessage::ScrollbarCancel);
            }
            return None;
        }
        self.chat.update(ChatMessage::Mouse { kind, column, row });
        if let Some(addr) = self.chat.take_pending_focus() {
            self.focus = Focus::Chat(addr);
        }
        if self.copy_on_select
            && let Some(text) = self.chat.take_pending_copy()
        {
            return Some(SessionEffect::CopyToClipboard { text });
        }
        None
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect) {
        if self.mode == ScreenMode::SideQuestion {
            self.view_side_question(frame, area);
            return;
        }
        let collapsed = self.sidebar.collapsed_at(area.width);
        let content_area = if collapsed {
            area
        } else {
            let [sidebar_area, content_area] = Layout::horizontal([Length(30), Min(0)])
                .spacing(1)
                .areas(area);
            self.sidebar.view(frame, sidebar_area);
            content_area
        };

        let title = match &self.session_title {
            Some(t) if !t.is_empty() => t.clone(),
            _ => NEW_SESSION_TITLE.to_string(),
        };
        let bash_mode = self.is_bash_mode();
        // The composer's focus bar column sits outside the text input; the
        // input wraps against the width that remains.
        let prompt_width = content_area.width.saturating_sub(FOCUS_BAR_WIDTH);
        let input_height = if self.permission.open {
            self.permission.desired_height(content_area.width as usize)
        } else if self.question.open {
            self.question.desired_height(content_area.width as usize)
        } else if self.passphrase.open {
            self.passphrase.desired_height(content_area.width as usize)
        } else if self.slash_guard.active() {
            self.slash_guard.desired_height(content_area.width as usize)
        } else {
            self.input.desired_height(prompt_width as usize)
        };
        let working_rows = working_rows(&self.working_todos);
        let strip_rows = if self.permission.open
            || self.question.open
            || self.passphrase.open
            || self.slash_guard.active()
        {
            0
        } else {
            pending_strip_rows(&self.pending)
        };
        let [
            title_area,
            todos_area,
            history_area,
            strip_area,
            input_area,
            status_area,
            info_area,
            footer_area,
        ] = Layout::vertical([
            Length(1),
            Length(working_rows),
            Min(0),
            Length(strip_rows),
            Length(input_height),
            Length(1),
            Length(u16::from(collapsed)),
            Length(1),
        ])
        .areas(content_area);
        self.history_area.set(history_area);
        self.input_area.set(input_area);

        frame.render_widget(
            Paragraph::new(theme::title_header(&title))
                .bg(theme::surface())
                .alignment(Alignment::Center),
            title_area,
        );

        if working_rows > 0 {
            let todos_block = Block::new()
                .bg(theme::surface())
                .padding(Padding::horizontal(2));
            let todos_inner = todos_block.inner(todos_area);
            frame.render_widget(todos_block, todos_area);
            frame.render_widget(
                Paragraph::new(working_todo_lines(&self.working_todos, todos_inner.width)),
                todos_inner,
            );
        }

        let history_block = Block::new().padding(Padding::horizontal(2));
        let history_inner = history_block.inner(history_area);
        frame.render_widget(history_block, history_area);
        if self.side.is_open() {
            self.side.view(frame, history_inner);
        } else {
            self.chat.view(frame, history_inner, self.focused_block());
        }

        // The pending-attachment strip sits directly above the composer,
        // aligned with the content column's left padding so the chips line
        // up under the chat.
        if strip_rows > 0
            && let Some(lines) = pending_strip_lines(&self.pending)
        {
            let strip_block = Block::new().padding(Padding::horizontal(2));
            frame.render_widget(Paragraph::new(lines), strip_block.inner(strip_area));
        }

        if self.permission.open {
            self.permission.view(frame, input_area);
        } else if self.question.open {
            self.question.view(frame, input_area);
        } else if self.passphrase.open {
            self.passphrase.view(frame, input_area);
        } else if self.slash_guard.active() {
            self.slash_guard.view(frame, input_area);
        } else {
            let [bar_area, text_area] =
                Layout::horizontal([Length(FOCUS_BAR_WIDTH), Min(0)]).areas(input_area);
            let input_focused = matches!(self.focus, Focus::Input);
            self.input.view(frame, text_area);
            if input_focused {
                // The reserved column outside the text input; left blank while
                // the composer is not focused.
                paint_focus_bar(
                    frame.buffer_mut(),
                    bar_area.x,
                    bar_area.y,
                    bar_area.bottom(),
                );
            }
        }

        if !self.question.open && !self.passphrase.open && self.slash.active() {
            let rect = self.slash.popup_rect(history_area, input_area);
            self.slash.view(frame, rect);
        }
        // The bash popup floats over the chat content, directly above the
        // input area; painted last so it sits on top of everything else in
        // the content column.
        if !self.question.open && !self.passphrase.open {
            self.bash.view(frame, history_area, input_area);
        }

        // The search tooltip floats over the chat's top-right corner; painted
        // after everything else in the content column so it stays on top. The
        // chat's paint pass reported the visible match count this frame.
        self.search
            .view(frame, history_area, self.chat.search_matches.get());

        let connection = self.provider.as_ref().map(|p| {
            let mut spans = vec![Span::raw(p.clone()).fg(theme::text())];
            if let Some(m) = &self.model {
                spans.push(Span::raw(":").fg(theme::text_muted()));
                // The model's display name when the catalog has one, else the
                // id itself.
                let label = self.model_display.as_deref().unwrap_or(m);
                spans.push(Span::raw(label.to_string()).fg(theme::text_dim()));
                if let Some(v) = &self.variant {
                    spans.push(Span::raw(":").fg(theme::text_muted()));
                    spans.push(Span::raw(v.clone()).fg(theme::accent()));
                }
            }
            Line::from(spans)
        });
        let [status_area, conn_area] = match &connection {
            Some(line) => {
                let width = line.width() as u16;
                Layout::horizontal([Constraint::Min(0), Constraint::Length(width)])
                    .areas(status_area)
            }
            None => [status_area, Rect::ZERO],
        };
        if let Some(line) = connection {
            frame.render_widget(Paragraph::new(line).alignment(Alignment::Right), conn_area);
        }

        let status = match self.status.as_deref() {
            Some(status) => Some((status, self.busy_kind)),
            None if self.is_busy() => Some(("Working...", BusyKind::Tool)),
            None => None,
        };
        if let Some(retry) = &self.retry {
            let remaining = retry
                .deadline
                .saturating_duration_since(std::time::Instant::now());
            let secs = (remaining.as_secs_f64()).ceil().max(1.0) as u64;
            let lead = if retry.message.is_empty() { "" } else { ". " };
            let text = format!(
                "{lead}Retry in {secs}s [{}/{}]",
                retry.attempt, retry.max_attempts
            );
            // The countdown is the row's actionable half, so it keeps its whole
            // width; the failure's own text — a provider error body can run far
            // past the row — takes what the spinner and countdown leave and is
            // elided past it.
            let spinner = super::spinner::wait_spinner();
            let reserved = spinner.width() + 1 + UnicodeWidthStr::width(text.as_str());
            let budget = usize::from(status_area.width).saturating_sub(reserved);
            let spans = vec![
                spinner,
                Span::raw(" "),
                elided_span(&retry.message, budget, theme::error()),
                Span::raw(text).fg(theme::error()),
            ];
            frame.render_widget(Paragraph::new(Line::from(spans)), status_area);
        } else if let Some((status, kind)) = status {
            let mut spans = Vec::new();
            let spinner_span = match kind {
                BusyKind::Idle => None,
                BusyKind::Initializing => Some(super::spinner::initializing_spinner()),
                BusyKind::Generating => Some(super::spinner::generating_spinner()),
                BusyKind::Tool => Some(super::spinner::tool_spinner()),
                BusyKind::Waiting => Some(super::spinner::wait_spinner()),
            };

            if let Some(spinner_span) = spinner_span {
                spans.push(spinner_span);
                spans.push(Span::raw(" "));
            }
            spans.push(Span::raw(status).fg(theme::text_muted()));
            frame.render_widget(Paragraph::new(Line::from(spans)), status_area);
        }

        if collapsed {
            let info = self.sidebar.collapsed_line(usize::from(info_area.width));
            frame.render_widget(Paragraph::new(info), info_area);
        }

        if let Some(error) = &self.error {
            frame.render_widget(
                Paragraph::new(error.as_str()).fg(theme::error()),
                footer_area,
            );
        } else {
            let recall = self
                .chat
                .has_steered()
                .then(|| self.keys.label(KeyAction::RecallSteered))
                .flatten()
                .map(|key| (key, "recall steered"));
            let input_selection = self.input.buffer.selection().is_some();
            let (ctrl_c_action, ctrl_c_label) = if input_selection || self.chat.has_selection() {
                (KeyAction::Copy, "copy")
            } else if self.input.is_empty() {
                (KeyAction::Quit, "quit")
            } else {
                (KeyAction::ClearInput, "clear")
            };
            let ctrl_c = self
                .keys
                .label(ctrl_c_action)
                .map(|key| (key, ctrl_c_label));
            let cut = input_selection
                .then(|| self.keys.label(KeyAction::Cut))
                .flatten()
                .map(|key| (key, "cut"));
            let footer = if self.unstaged.active() {
                theme::help_line(&[
                    ("s", "stage & send"),
                    ("c", "send anyway"),
                    ("Esc", "cancel"),
                ])
            } else if self.slash_guard.active() {
                theme::help_line(&[("Enter", "send anyway"), ("Esc", "keep editing")])
            } else if self.side.is_open() {
                let escape = if self.side.is_running() {
                    ("Esc", "stop")
                } else {
                    ("Esc", "close")
                };
                theme::help_line(&[escape, ("↑↓", "scroll"), ("PgUp/PgDn", "page")])
            } else if !self.question.open && !self.passphrase.open && self.slash.active() {
                theme::help_line(&[("Tab", "complete"), ("↑↓", "select"), ("Esc", "dismiss")])
            } else if self.chat.is_streaming() {
                let mut bindings = Vec::new();
                if bash_mode {
                    bindings.push(("Enter".to_string(), "run"));
                }
                bindings.push(("Esc×2".to_string(), "interrupt"));
                if let Some(key) = self.keys.label(KeyAction::CommandMenu) {
                    bindings.push((key, "commands"));
                }
                if let Some((key, label)) = &ctrl_c {
                    bindings.push((key.clone(), *label));
                }
                if let Some((key, label)) = &cut {
                    bindings.push((key.clone(), *label));
                }
                if let Some((key, label)) = &recall {
                    bindings.push((key.clone(), *label));
                }
                key_hints(&bindings)
            } else {
                let enter = if bash_mode { "run" } else { "send" };
                let mut bindings = vec![("Enter".to_string(), enter)];
                if let Some(key) = self.keys.label(KeyAction::CommandMenu) {
                    bindings.push((key, "commands"));
                }
                if let Some((key, label)) = &ctrl_c {
                    bindings.push((key.clone(), *label));
                }
                if let Some((key, label)) = &cut {
                    bindings.push((key.clone(), *label));
                }
                if let Some((key, label)) = &recall {
                    bindings.push((key.clone(), *label));
                }
                if self.chat.has_images() {
                    bindings.push(("/".to_string(), "images"));
                }
                key_hints(&bindings)
            };
            let workspace = if collapsed {
                workspace_footer_budget(footer_area.width, footer.width())
                    .map(|budget| self.sidebar.workspace_line(budget))
            } else {
                None
            }
            .filter(|line| line.width() > 0);
            if let Some(workspace) = workspace {
                let [hints_area, _, workspace_area] =
                    Layout::horizontal([Length(footer.width() as u16), Length(2), Min(0)])
                        .areas(footer_area);
                frame.render_widget(Paragraph::new(footer).fg(theme::text_muted()), hints_area);
                frame.render_widget(
                    Paragraph::new(workspace).alignment(Alignment::Right),
                    workspace_area,
                );
            } else {
                frame.render_widget(Paragraph::new(footer).fg(theme::text_muted()), footer_area);
            }
        }

        // The subagent drawer covers most of the content column (chat and
        // composer both) from the right, leaving a strip of the chat visible
        // on the left, dimmed to push it back.
        if self.chat.is_drawer_open() {
            let keep = (content_area.width / 4)
                .clamp(6, 24)
                .min(content_area.width);
            let drawer = Rect {
                x: content_area.x + keep,
                y: content_area.y,
                width: content_area.width.saturating_sub(keep),
                height: content_area.height,
            };
            let behind = Rect {
                x: content_area.x,
                y: content_area.y,
                width: keep,
                height: content_area.height,
            };
            dim_area(frame.buffer_mut(), behind);
            self.chat.view_drawer(frame, drawer);
            return;
        }

        // The unstaged-files prompt is modal: painted last so it covers the
        // composer and the history behind it.
        self.unstaged.view(frame, area);
    }

    /// A `/btw` side question's own tab: the side panel filled across the
    /// column, with its permission/passphrase prompt over the footer when a
    /// fork tool pauses on one.
    fn view_side_question(&self, frame: &mut Frame<'_>, area: Rect) {
        let block = Block::new().padding(Padding::horizontal(2));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let prompt_height = if self.permission.open {
            self.permission.desired_height(inner.width as usize)
        } else if self.passphrase.open {
            self.passphrase.desired_height(inner.width as usize)
        } else {
            0
        };
        let [body_area, prompt_area, footer_area] =
            Layout::vertical([Min(0), Length(prompt_height), Length(1)]).areas(inner);
        self.side.view(frame, body_area);
        if self.permission.open {
            self.permission.view(frame, prompt_area);
        } else if self.passphrase.open {
            self.passphrase.view(frame, prompt_area);
        }
        if let Some(error) = &self.error {
            frame.render_widget(
                Paragraph::new(error.as_str()).fg(theme::error()),
                footer_area,
            );
            return;
        }
        let escape = if self.side.is_running() {
            ("Esc", "stop & close")
        } else {
            ("Esc", "close")
        };
        let mut bindings = vec![(escape.0.to_string(), escape.1)];
        if let Some(tabs) = self.keys.pair_label(KeyAction::TabPrev, KeyAction::TabNext) {
            bindings.push((tabs, "tabs"));
        }
        bindings.push(("↑↓".to_string(), "scroll"));
        let hints = key_hints(&bindings);
        frame.render_widget(Paragraph::new(hints).fg(theme::text_muted()), footer_area);
    }
}

#[derive(Debug, PartialEq)]
pub enum SessionEffect {
    /// Send a prompt. `model` is the per-turn streaming override
    /// (`<provider_kind>/<model>` from a custom command's frontmatter);
    /// `None` streams on the active provider. `attachments` are the composer's
    /// pending attachment paths from the composer's attach strip (picked in the
    /// finder, dropped, pasted, or read off the clipboard).
    SendMessage {
        content: String,
        attachments: Vec<String>,
        model: Option<String>,
    },
    /// Read an image off the system clipboard for the composer (reply:
    /// `Event::ClipboardImage`, or `Event::AttachmentNotice` on failure).
    AttachClipboard,
    /// Run a bash-mode (`!`-prefixed) command locally through the resolved
    /// shell. Never persisted, never sent to the model.
    RunBash {
        command: String,
    },
    CancelStream,
    /// Close the `/btw` side-question tab the screen belongs to (Escape): the
    /// app stops its fork if still running and removes the tab.
    CloseSideQuestionTab,
    AnswerQuestion {
        id: u64,
        answers: Option<Vec<Vec<String>>>,
    },
    /// Resolve a pending permission ask (`id` from `PermissionRequested`).
    PermissionDecide {
        id: u64,
        decision: shuvarie_core::PermissionAnswer,
    },
    /// Resolve a pending GPG passphrase prompt (`id` from
    /// `PassphraseRequested`). `None` cancels the prompt.
    PassphraseAnswer {
        id: u64,
        passphrase: Option<String>,
    },
    RunCommand {
        action: CommandRef,
        /// Free-form arguments after the command name (e.g. `/title My
        /// title`); `None` for menu launches (Ctrl+M or the slash menu).
        args: Option<String>,
    },
    RecallSteered {
        stacked: bool,
    },
    /// Fetch attachment media for the chat pane's image blocks (reply:
    /// `Event::AttachmentMedia`). Payload-free hashes render as unloaded
    /// chips.
    LoadMedia {
        hashes: Vec<String>,
    },
    /// Preview the composer's pending attachments for the attach strip (reply:
    /// `Event::AttachmentsProbed`, matched by `token`).
    ProbeAttachments {
        token: u64,
        paths: Vec<String>,
    },
    /// Open the attachment picker dialog over `dir` (the `/attach` argument;
    /// `None` searches the workspace root). The app owns the dialog and the
    /// ranking requests; the session only asks for it because a slash submit
    /// reaches the app through an effect.
    OpenAttachFinder {
        dir: Option<String>,
    },
    /// Open the media viewer over the session's images: `items` are the
    /// viewer's gallery (image sha + name, display order) and `selected` is
    /// the image to land on (an sha when opened by click, `None` = the
    /// most recent). The viewer fetches its own bytes via `LoadAttachmentMedia`.
    OpenMediaViewer {
        items: Vec<(String, String)>,
        selected: Option<String>,
    },
    /// Store `text` on the system clipboard (written as OSC 52 by the render
    /// loop).
    CopyToClipboard {
        text: String,
    },
}

/// How a pending attachment entered the composer: where it came from decides
/// how the strip labels it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingOrigin {
    /// Picked in the `/attach` finder: the path is workspace-relative (or
    /// absolute outside the workspace), so the whole path is the label.
    Picked,
    /// Dropped, pasted, or read off the clipboard: the path is often a long
    /// absolute one, so the file name is the label.
    Dropped,
}

/// One chip of the composer's pending-attachment strip: the path and its
/// shallow probe (metadata only; send time does the real work). `probe` is
/// `None` between an attachment's appearance and the core's reply.
#[derive(Debug, Clone)]
pub(crate) struct PendingAttachment {
    /// The decoded filesystem path (no escaping, no `@`).
    path: String,
    origin: PendingOrigin,
    probe: Option<shuvarie_core::attachments::AttachmentProbe>,
}

impl PendingAttachment {
    /// A picked chip with no probe yet: the seam the popup tests use to paint a
    /// list without round-tripping probes through the core.
    #[cfg(test)]
    pub(crate) fn from_path(path: &str) -> Self {
        Self {
            path: path.to_string(),
            origin: PendingOrigin::Picked,
            probe: None,
        }
    }

    /// The chip's label: the picked path as the finder showed it, the file name
    /// for a dropped/pasted path (a staged clipboard file's full path is
    /// noise).
    fn label(&self) -> String {
        match self.origin {
            PendingOrigin::Picked => self.path.clone(),
            PendingOrigin::Dropped => file_name(&self.path),
        }
    }

    /// The chip's line, shared by the composer strip and the
    /// `/manage-attachments` list so both read the same way.
    pub(crate) fn line(&self) -> Line<'static> {
        let Some(probe) = &self.probe else {
            return Line::from(vec![
                Span::raw("·").fg(theme::text_dim()),
                Span::raw(format!(" {} — checking...", self.label())).fg(theme::text_dim()),
            ]);
        };
        if let Some(error) = &probe.error {
            return Line::from(vec![
                Span::raw("✗").fg(theme::warning()),
                Span::raw(format!(" {}", self.label())).fg(theme::text()),
                Span::raw(format!(" — {error}")).fg(theme::warning()),
            ]);
        }
        let (icon, color, kind) = match probe.kind {
            Some(AttachmentKind::Image) => (
                crate::tui::session::media::CHIP_ICON_IMAGE,
                theme::accent(),
                "image",
            ),
            Some(AttachmentKind::Document) => (
                crate::tui::session::media::CHIP_ICON_DOC,
                theme::text(),
                "document",
            ),
            None => ("▪", theme::text_dim(), "file"),
        };
        let size = match probe.size {
            Some(size) => format!(" · {}", format_size(size)),
            None => String::new(),
        };
        Line::from(vec![
            Span::raw(icon).fg(color),
            Span::raw(format!(" {} — {kind}{size}", self.label())).fg(color),
        ])
    }
}

/// The file name of a path, falling back to the whole path when it has none.
fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.to_string())
}

/// Rows the pending-attachment strip reserves above the input: up to two chip
/// rows plus an overflow hint, nothing while empty.
fn pending_strip_rows(pending: &[PendingAttachment]) -> u16 {
    (pending.len().min(2) + usize::from(pending.len() > 2)) as u16
}

/// The strip's lines: one chip per row (two visible) and an overflow hint.
fn pending_strip_lines(pending: &[PendingAttachment]) -> Option<Vec<Line<'static>>> {
    if pending.is_empty() {
        return None;
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    for chip in pending.iter().take(2) {
        lines.push(chip.line());
    }
    let overflow = pending.len().saturating_sub(2);
    if overflow > 0 {
        lines.push(Line::from(format!("… +{overflow} more")).fg(theme::text_muted()));
    }
    Some(lines)
}

/// Rows the working-todos strip occupies below the title bar: one per
/// in-progress item up to [`MAX_WORKING_ROWS`], plus an overflow hint row.
fn working_rows(todos: &[shuvarie_core::tools::todos::TodoItem]) -> u16 {
    let n = todos.len();
    if n == 0 {
        0
    } else {
        (n.min(MAX_WORKING_ROWS) + usize::from(n > MAX_WORKING_ROWS)) as u16
    }
}

/// The strip's lines: `~ #id text` per in-progress todo, truncated to the
/// strip width, then an overflow hint when more items are working.
fn working_todo_lines(
    todos: &[shuvarie_core::tools::todos::TodoItem],
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for item in todos.iter().take(MAX_WORKING_ROWS) {
        let prefix = format!("~ #{} ", item.id);
        let text_width = usize::from(width).saturating_sub(prefix.chars().count() + 1);
        lines.push(Line::from(vec![
            Span::raw("~").fg(theme::warning()),
            Span::raw(format!(" #{} ", item.id)).fg(theme::text_muted()),
            elided_span(&item.text, text_width, theme::text()),
        ]));
    }
    let overflow = todos.len().saturating_sub(MAX_WORKING_ROWS);
    if overflow > 0 {
        lines.push(Line::from(format!("… +{overflow} more in progress")).fg(theme::text_muted()));
    }
    lines
}

/// A span truncated to `max_width` display columns, ending with `…` when
/// characters were dropped.
fn elided_span(text: &str, max_width: usize, color: Color) -> Span<'static> {
    if UnicodeWidthStr::width(text) <= max_width {
        return Span::raw(text.to_string()).fg(color);
    }
    if max_width == 0 {
        return Span::raw(String::new()).fg(color);
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw >= max_width {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    Span::raw(out).fg(color)
}

/// `text` flattened to a single display line: every run of whitespace — the
/// newlines and tabs a provider's multi-line error body carries included —
/// becomes one space, and the ends are trimmed.
fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Default for SessionScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionScreen {
    /// Turn the chat's pending media requests into a load effect. Empty →
    /// `None` so update arms without media keep returning `None`.
    fn drain_media(&mut self) -> Option<SessionEffect> {
        let hashes = self.chat.take_media_requests();
        (!hashes.is_empty()).then_some(SessionEffect::LoadMedia { hashes })
    }

    /// Sync the compose-side attachment surface: the pending attachments (the
    /// attach strip). They answer through effects queued into
    /// `deferred_effects` — the app hop drains them via
    /// [`SessionScreen::take_deferred_effects`] so a message with its own effect
    /// still gets them sent.
    ///
    /// The pending list is authoritative: attachments enter it by being picked
    /// in the finder, dropped, pasted, or read off the clipboard, and the buffer
    /// text carries none. When the list's path set differs from the last issued
    /// probe, the whole set is re-probed (preserving the probes of surviving
    /// paths).
    fn sync_compose(&mut self) {
        let paths: Vec<String> = self.pending.iter().map(|a| a.path.clone()).collect();
        // Re-probe whenever the set differs from the last issued probe — a new
        // attachment or a removal. An attachment is pushed straight into
        // `pending`, so the two path vectors can agree while the probe is still
        // outstanding.
        if paths != self.requested_probes {
            self.pending_token = self.pending_token.wrapping_add(1);
            self.requested_probes = paths.clone();
            if !paths.is_empty() {
                self.deferred_effects.push(SessionEffect::ProbeAttachments {
                    token: self.pending_token,
                    paths,
                });
            }
        }
    }

    /// Drop every pending attachment. Called on a submit that consumes the
    /// buffer (send, bash, a slash command) so an attachment never bleeds into
    /// the next prompt.
    fn clear_pending(&mut self) {
        self.pending.clear();
        self.requested_probes.clear();
    }

    /// Hold a path as a pending attachment, deduped by path (a repeat drop of
    /// the same file is a no-op). `probe` preloads the core-computed probe for a
    /// staged clipboard file; anything else is probed by the next
    /// [`SessionScreen::sync_compose`].
    fn push_pending(
        &mut self,
        path: String,
        origin: PendingOrigin,
        probe: Option<shuvarie_core::attachments::AttachmentProbe>,
    ) {
        if self.pending.iter().any(|a| a.path == path) {
            return;
        }
        self.pending.push(PendingAttachment {
            path,
            origin,
            probe,
        });
    }

    /// Queued core requests from the compose-side sync; the app hop sends
    /// each through `ctx.send`. Kept separate from `update`'s own effect so
    /// both survive one message.
    pub fn take_deferred_effects(&mut self) -> Vec<SessionEffect> {
        std::mem::take(&mut self.deferred_effects)
    }
}

/// The literal-send effect builder: the expanded prompt text plus the
/// composer's pending attachment paths.
fn send_message_effect(
    content: String,
    attachments: Vec<String>,
    model: Option<String>,
) -> SessionEffect {
    SessionEffect::SendMessage {
        content,
        attachments,
        model,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use shuvarie_core::tool_record::ToolRecord;
    use termina::event::Modifiers;

    use crate::tui::utils::hint_label;
    use crate::tui::workspace::WorkspaceInfo;

    fn todo_record(args_json: &str) -> ToolRecord {
        ToolRecord {
            name: "todo".into(),
            args_json: args_json.into(),
            output: String::new(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: 1,
            message_seq: 0,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: Vec::new(),
        }
    }

    fn todo_finish(output: &str) -> SessionMessage {
        SessionMessage::Chat(ChatMessage::ToolFinished {
            name: "todo".into(),
            ok: true,
            output: output.into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 0,
            call_id: None,
        })
    }

    pub(in crate::tui::session) fn draw(
        screen: &SessionScreen,
        w: u16,
        h: u16,
    ) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| screen.view(frame, frame.area()))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn key(screen: &SessionScreen, code: KeyCode) -> Option<SessionMessage> {
        screen.map_event(&termina::event::KeyEvent::new(
            code,
            termina::event::Modifiers::NONE,
        ))
    }

    fn row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..buf.area().width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    }

    fn text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Row text of the content pane only (sidebar is 30 cols + 1 gutter).
    pub(in crate::tui::session) fn content_row_text(
        buf: &ratatui::buffer::Buffer,
        y: u16,
    ) -> String {
        (31..buf.area().width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    }

    #[test]
    fn todo_tool_finish_fills_working_strip() {
        let mut screen = SessionScreen::new();
        screen.update(todo_finish(
            "Chapter 1 (0/2 done)\n  #1 [ ] plan it\n  #2 [~] write tests",
        ));
        assert_eq!(screen.working_todos.len(), 1);
        assert_eq!(screen.working_todos[0].id, 2);
        assert_eq!(screen.working_todos[0].text, "write tests");
    }

    #[test]
    fn todo_tool_finish_retains_the_full_list_for_the_popup() {
        let mut screen = SessionScreen::new();
        screen.update(todo_finish(
            "Chapter 1 \"Setup\" (1/3 done)\n  #1 [x] plan it\n  #2 [~] write tests\n  #3 [ ] ship it",
        ));
        let chapter = screen.todo_chapter();
        assert_eq!(chapter.id, 1);
        assert_eq!(chapter.title, "Setup");
        let todos = &chapter.items;
        assert_eq!(todos.len(), 3, "every item, not just the working ones");
        assert_eq!(
            todos[0].status,
            shuvarie_core::tools::todos::TodoStatus::Done
        );
        assert_eq!(todos[2].text, "ship it");
        assert_eq!(
            screen.working_todos.len(),
            1,
            "the strip stays in-progress only"
        );

        screen.update(todo_finish("Chapter 1 \"Setup\" (none)"));
        assert!(
            screen.todo_chapter().items.is_empty(),
            "an emptied list clears the snapshot"
        );
    }

    #[test]
    fn todo_tool_finish_with_empty_list_clears_state() {
        let mut screen = SessionScreen::new();
        screen.update(todo_finish("Chapter 1 (0/1 done)\n  #1 [~] write tests"));
        screen.update(todo_finish("Removed #1\n\nChapter 1 (none)"));
        assert!(screen.working_todos.is_empty());
        assert_eq!(
            (screen.sidebar.todos_done, screen.sidebar.todos_total),
            (0, 0)
        );
    }

    #[test]
    fn switching_chapters_moves_the_strip_and_the_counts() {
        let mut screen = SessionScreen::new();
        screen.update(todo_finish(
            "Chapter 1 (1/2 done)\n  #1 [x] plan it\n  #2 [~] write tests",
        ));
        // A new chapter (empty), then items added to it.
        screen.update(todo_finish(
            "Started chapter 2 \"Auth refactor\"\n\nChapter 2 \"Auth refactor\" (none)",
        ));
        assert_eq!(screen.todo_chapter().id, 2);
        assert!(screen.working_todos.is_empty(), "the new chapter is empty");

        screen.update(todo_finish(
            "Added #3 \"migrate\"\n\nChapter 2 \"Auth refactor\" (0/1 done)\n  #3 [ ] migrate",
        ));
        assert_eq!(screen.todo_chapter().items.len(), 1);
        assert_eq!(
            (screen.sidebar.todos_done, screen.sidebar.todos_total),
            (0, 1)
        );

        // Back to chapter 1: its own items and counts come back.
        screen.update(todo_finish(
            "Switched to chapter 1\n\nChapter 1 (1/2 done)\n  #1 [x] plan it\n  #2 [~] write tests",
        ));
        assert_eq!(screen.todo_chapter().id, 1);
        assert_eq!(screen.working_todos[0].text, "write tests");
        assert_eq!(
            (screen.sidebar.todos_done, screen.sidebar.todos_total),
            (1, 2)
        );
    }

    #[test]
    fn chapters_overview_leaves_the_snapshot_alone() {
        let mut screen = SessionScreen::new();
        screen.update(todo_finish("Chapter 1 (0/1 done)\n  #1 [~] write tests"));
        screen.update(todo_finish(
            "Chapters (2, current #1)\n  #1 [current] (0/1 done)\n  #2 \"Docs\" (none)",
        ));
        assert_eq!(screen.todo_chapter().id, 1);
        assert_eq!(screen.working_todos.len(), 1);
    }

    #[test]
    fn loaded_session_restores_context_metrics_in_sidebar() {
        let mut screen = SessionScreen::new();
        screen.sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        let mut session = shuvarie_core::Session::new();
        session.push_user("go");
        session.push_assistant("ok");
        session.last_usage = Some(
            TokenUsage::new()
                .input_tokens(Some(500))
                .output_tokens(Some(200))
                .total_tokens(Some(20_200))
                .cached_input_tokens(Some(19_400)),
        );
        screen.update(SessionMessage::Loaded {
            id: uuid::Uuid::now_v7(),
            title: "t".into(),
            session,
        });

        let rendered = text(screen.sidebar.rendered_lines());
        assert!(
            rendered.contains("20.2k/200k (10%)"),
            "restored request seeds the anchor: {rendered}"
        );
        assert!(rendered.contains("R20k"), "body: {rendered}");
        assert!(rendered.contains("CH97%"), "body: {rendered}");

        screen.update(SessionMessage::Reset);
        let rendered = text(screen.sidebar.rendered_lines());
        assert!(
            !rendered.contains("R20k") && !rendered.contains("CH97%"),
            "reset drops the restored metrics: {rendered}"
        );
    }

    /// A refused or failed `/compact` exits through `ShowError` with no
    /// compacted reload; the conversation did not change, so the sidebar's
    /// latest-request metrics (occupancy, read tokens, cache hit) must
    /// survive the attempt instead of staying blanked until the next turn.
    #[test]
    fn failed_compaction_keeps_sidebar_request_metrics() {
        let mut screen = SessionScreen::new();
        screen.sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        screen.update(SessionMessage::UsageUpdate {
            usage: TokenUsage::new().total_tokens(Some(84_000)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });

        screen.update(SessionMessage::CompactionStarted);
        screen.update(SessionMessage::ShowError {
            error: "nothing to compact — everything before the kept recent messages is already \
                    summarized"
                .into(),
        });

        let rendered = text(screen.sidebar.rendered_lines());
        assert!(
            rendered.contains("84k/200k (42%)"),
            "a failed compact keeps the occupancy anchor: {rendered}"
        );
        assert!(rendered.contains("R84k"), "body: {rendered}");
    }

    /// A successful `/compact` reloads the session; the kept tail's last
    /// request is the newest measured one, so the reseed restores the
    /// request metrics (which can still overstate until the next turn).
    #[test]
    fn compacted_reload_reseeds_sidebar_request_metrics() {
        let mut screen = SessionScreen::new();
        screen.sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        screen.update(SessionMessage::UsageUpdate {
            usage: TokenUsage::new().total_tokens(Some(84_000)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });

        screen.update(SessionMessage::CompactionStarted);
        let mut session = shuvarie_core::Session::new();
        session.last_usage = Some(
            TokenUsage::new()
                .input_tokens(Some(500))
                .output_tokens(Some(200))
                .total_tokens(Some(20_200))
                .cached_input_tokens(Some(19_400)),
        );
        screen.update(SessionMessage::SessionCompacted { session });

        let rendered = text(screen.sidebar.rendered_lines());
        assert!(
            rendered.contains("20.2k/200k (10%)"),
            "compacted reload reseeds the anchor: {rendered}"
        );
        assert!(rendered.contains("R20k"), "body: {rendered}");
        assert!(rendered.contains("CH97%"), "body: {rendered}");
    }

    #[test]
    fn loaded_session_replays_working_todos() {
        let mut screen = SessionScreen::new();
        let mut session = shuvarie_core::Session::new();
        session.push_user("go");
        session.push_assistant("ok");
        session.tool_records = vec![todo_record(
            r#"{"op":"add","text":"write tests","status":"in_progress"}"#,
        )];
        screen.update(SessionMessage::Loaded {
            id: uuid::Uuid::now_v7(),
            title: "t".into(),
            session,
        });
        assert_eq!(screen.working_todos.len(), 1);
        assert_eq!(screen.working_todos[0].text, "write tests");
    }

    #[test]
    fn reset_clears_working_todos() {
        let mut screen = SessionScreen::new();
        screen.update(todo_finish("Chapter 1 (0/1 done)\n  #1 [~] write tests"));
        screen.update(SessionMessage::Reset);
        assert!(screen.working_todos.is_empty());
    }

    #[test]
    fn gen_title_availability_tracks_session_and_first_prompt() {
        fn available(screen: &SessionScreen, action: CommandAction) -> bool {
            screen.slash.available(action)
        }

        let mut screen = SessionScreen::new();
        // A fresh screen has neither a session nor a user prompt.
        assert!(screen.session_id.is_none());
        screen.update(SessionMessage::SpinnerUpdate);
        assert!(!available(&screen, CommandAction::GenTitle));

        // A loaded session with a user prompt enables the command.
        let mut session = shuvarie_core::Session::new();
        session.push_user("go");
        session.push_assistant("ok");
        screen.update(SessionMessage::Loaded {
            id: uuid::Uuid::now_v7(),
            title: "t".into(),
            session,
        });
        // Availability resyncs on the next update.
        screen.update(SessionMessage::SpinnerUpdate);
        assert!(available(&screen, CommandAction::GenTitle));

        // Resetting back to a fresh screen hides it again.
        screen.update(SessionMessage::Reset);
        screen.update(SessionMessage::SpinnerUpdate);
        assert!(!available(&screen, CommandAction::GenTitle));
    }

    /// A peak/off-peak schedule fixture, resolved the way the catalog's own
    /// entries are: a provider-wide window list.
    fn peak_schedule_fixture() -> shuvarie_core::peaks::PeakSchedule {
        let provider: selune::Provider = serde_json::from_value(serde_json::json!({
            "name": "Test",
            "id": "test",
            "peaks": { "periods": [{ "start": "09:00", "end": "12:00" }] },
            "models": [{
                "id": "m",
                "modelCode": "test-org/m",
                "name": "M",
                "reasoning": false,
                "attachment": false,
                "limit": {},
                "cost": {}
            }]
        }))
        .expect("fixture provider");
        shuvarie_core::peaks::PeakSchedule::resolve(&provider, "m").expect("fixture schedule")
    }

    #[test]
    fn peak_table_availability_follows_the_active_schedule() {
        fn available(screen: &SessionScreen, action: CommandAction) -> bool {
            screen.slash.available(action)
        }

        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::SpinnerUpdate);
        assert!(
            !available(&screen, CommandAction::PeakTable),
            "no schedule, no table"
        );

        screen.update(SessionMessage::UpdateConfig {
            provider: Some("DeepSeek".into()),
            model: Some("deepseek-v4-pro".into()),
            model_display: None,
            variant: None,
            context_length: None,
            peaks: Some(peak_schedule_fixture()),
        });
        // Availability resyncs on the next update (the sidebar carries the
        // schedule; `sync_slash` runs before the message is applied).
        screen.update(SessionMessage::SpinnerUpdate);
        assert!(available(&screen, CommandAction::PeakTable));

        // Switching to a model the catalog bills flat hides it again.
        screen.update(SessionMessage::UpdateConfig {
            provider: Some("Anthropic".into()),
            model: Some("claude-sonnet-4-5".into()),
            model_display: None,
            variant: None,
            context_length: None,
            peaks: None,
        });
        screen.update(SessionMessage::SpinnerUpdate);
        assert!(!available(&screen, CommandAction::PeakTable));

        // The alias still parses to the builtin action: whether the model has a
        // schedule is the app's call (it reports the refusal).
        screen.input.buffer.set("/peak-table");
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::RunCommand {
                action: CommandRef::Builtin(CommandAction::PeakTable),
                args: None
            })
        ));
    }

    #[test]
    fn working_strip_renders_below_title_and_takes_layout_space() {
        let mut screen = SessionScreen::new();
        screen.session_title = Some("T".into());
        screen.chat.update(ChatMessage::BeginUserTurn {
            content: "first prompt".into(),
            attachments: Vec::new(),
        });
        screen.update(todo_finish(
            "Chapter 1 (0/1 done)\n  #1 [~] refactor the parser",
        ));
        let buf = draw(&screen, 80, 24);
        assert_eq!(row_text(&buf, 0).trim(), "T", "title row");
        let strip = row_text(&buf, 1);
        assert!(strip.contains("~ #1"), "strip row 1: {strip:?}");
        assert!(
            strip.contains("refactor the parser"),
            "strip row 1: {strip:?}"
        );
        let chat_row = row_text(&buf, 3);
        assert!(
            chat_row.contains("first prompt"),
            "history starts below the strip: {chat_row:?}"
        );
    }

    #[test]
    fn provider_model_renders_right_aligned_on_status_row() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::UpdateConfig {
            provider: Some("Anthropic".into()),
            model: Some("claude-sonnet-4-5".into()),
            model_display: None,
            variant: None,
            context_length: Some(200_000),
            peaks: None,
        });
        assert_eq!(screen.provider.as_deref(), Some("Anthropic"));
        assert_eq!(screen.model.as_deref(), Some("claude-sonnet-4-5"));

        let buf = draw(&screen, 80, 24);
        let status_row = content_row_text(&buf, 22);
        assert!(
            status_row.ends_with("Anthropic:claude-sonnet-4-5"),
            "status row: {status_row:?}"
        );
        let sidebar_row = row_text(&buf, 2);
        assert!(
            !sidebar_row.contains("Anthropic"),
            "sidebar must not show the provider: {sidebar_row:?}"
        );
    }

    #[test]
    fn model_display_name_renders_instead_of_the_model_id() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::UpdateConfig {
            provider: Some("Anthropic".into()),
            model: Some("claude-sonnet-4-5".into()),
            model_display: Some("Claude Sonnet 4.5".into()),
            variant: None,
            context_length: Some(200_000),
            peaks: None,
        });

        let buf = draw(&screen, 80, 24);
        let status_row = content_row_text(&buf, 22);
        assert!(
            status_row.ends_with("Anthropic:Claude Sonnet 4.5"),
            "status row: {status_row:?}"
        );
        assert!(
            !status_row.contains("claude-sonnet-4-5"),
            "the model id must not show when a display name is known: {status_row:?}"
        );
    }

    #[test]
    fn variant_renders_after_the_model_on_status_row() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::UpdateConfig {
            provider: Some("Anthropic".into()),
            model: Some("claude-sonnet-4-5".into()),
            model_display: None,
            variant: Some("high".into()),
            context_length: Some(200_000),
            peaks: None,
        });

        let buf = draw(&screen, 80, 24);
        let status_row = content_row_text(&buf, 22);
        assert!(
            status_row.ends_with("Anthropic:claude-sonnet-4-5:high"),
            "status row: {status_row:?}"
        );

        screen.update(SessionMessage::UpdateConfig {
            provider: Some("Anthropic".into()),
            model: Some("claude-sonnet-4-5".into()),
            model_display: None,
            variant: None,
            context_length: Some(200_000),
            peaks: None,
        });
        let buf = draw(&screen, 80, 24);
        let status_row = content_row_text(&buf, 22);
        assert!(
            status_row.ends_with("Anthropic:claude-sonnet-4-5"),
            "variant dropped from the display when unset: {status_row:?}"
        );
    }

    #[test]
    fn variant_renders_after_the_model_display_name() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::UpdateConfig {
            provider: Some("Anthropic".into()),
            model: Some("claude-sonnet-4-5".into()),
            model_display: Some("Claude Sonnet 4.5".into()),
            variant: Some("high".into()),
            context_length: Some(200_000),
            peaks: None,
        });

        let buf = draw(&screen, 80, 24);
        let status_row = content_row_text(&buf, 22);
        assert!(
            status_row.ends_with("Anthropic:Claude Sonnet 4.5:high"),
            "status row: {status_row:?}"
        );
    }

    #[test]
    fn working_strip_hidden_when_nothing_in_progress() {
        let mut screen = SessionScreen::new();
        screen.chat.update(ChatMessage::BeginUserTurn {
            content: "first prompt".into(),
            attachments: Vec::new(),
        });
        let buf = draw(&screen, 80, 24);
        assert!(
            content_row_text(&buf, 1).trim().is_empty(),
            "no strip row when no todos: {:?}",
            content_row_text(&buf, 1)
        );
        let chat_row = content_row_text(&buf, 2);
        assert!(
            chat_row.contains("first prompt"),
            "history starts right below the title: {chat_row:?}"
        );
    }

    #[test]
    fn working_strip_caps_rows_with_overflow_hint() {
        let mut screen = SessionScreen::new();
        let rows = (1..=4)
            .map(|i| format!("  #{i} [~] task number {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        screen.update(todo_finish(&format!("Chapter 1 (0/4 done)\n{rows}")));
        assert_eq!(screen.working_todos.len(), 4);
        let buf = draw(&screen, 80, 24);
        let strip = (1..5)
            .map(|y| row_text(&buf, y as u16))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            strip.contains("task number 3"),
            "capped at 3 items: {strip:?}"
        );
        assert!(
            !strip.contains("task number 4"),
            "capped at 3 items: {strip:?}"
        );
        assert!(strip.contains("+1 more in progress"), "overflow: {strip:?}");
    }

    #[test]
    fn working_strip_truncates_long_text() {
        let mut screen = SessionScreen::new();
        screen.update(todo_finish(
            "Chapter 1 (0/1 done)\n  #1 [~] a very long todo text that should be cut off before the end",
        ));
        let buf = draw(&screen, 60, 24);
        let strip = content_row_text(&buf, 1);
        assert!(strip.contains('…'), "elided: {strip:?}");
        assert!(
            !strip.contains("before the end"),
            "truncated to strip width: {strip:?}"
        );
    }

    fn retry_screen(seconds: u64, attempt: usize) -> SessionScreen {
        retry_screen_with("connection reset by peer (os error 104)", seconds, attempt)
    }

    fn retry_screen_with(message: &str, seconds: u64, attempt: usize) -> SessionScreen {
        let mut screen = SessionScreen::new();
        screen.retry = Some(RetryWait::new(
            "Connection reset".into(),
            message,
            attempt,
            10,
            std::time::Instant::now() + std::time::Duration::from_secs(seconds),
        ));
        screen
    }

    fn find_row(buf: &ratatui::buffer::Buffer, needle: &str) -> (u16, String) {
        (0..buf.area().height)
            .map(|y| (y, row_text(buf, y)))
            .find(|(_, text)| text.contains(needle))
            .unwrap_or_else(|| panic!("row containing {needle:?} should render"))
    }

    #[test]
    fn retry_countdown_renders_in_status_row() {
        let buf = draw(&retry_screen(3, 1), 100, 24);
        let (y, text) = find_row(&buf, "Retry in");
        assert!(
            text.contains("connection reset by peer (os error 104). Retry in 3s [1/10]"),
            "row {y}: {text:?}"
        );
    }

    #[test]
    fn retry_countdown_ceils_remaining_seconds() {
        let buf = draw(&retry_screen(4, 2), 100, 24);
        let (_, text) = find_row(&buf, "Retry in");
        assert!(text.contains("Retry in 4s [2/10]"), "ceil: {text:?}");
    }

    #[test]
    fn retry_countdown_is_red() {
        let _guard = crate::tui::theme::lock_for_tests();
        let buf = draw(&retry_screen(3, 1), 100, 24);
        let (y, text) = find_row(&buf, "Retry in");
        let col = text.find("connection reset").unwrap() as u16;
        assert_eq!(
            buf[(col, y)].fg,
            theme::error(),
            "countdown text renders in ERROR color"
        );
    }

    #[test]
    fn retry_scheduled_sets_busy_and_state() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::RetryScheduled {
            reason: "Connection timed out".into(),
            message: "error sending request: operation timed out".into(),
            attempt: 3,
            max_attempts: 10,
            delay_ms: 10_000,
        });
        let retry = screen.retry.as_ref().expect("retry state");
        assert_eq!(retry.message, "error sending request: operation timed out");
        assert_eq!(retry.attempt, 3);
        assert_eq!(retry.max_attempts, 10);
        assert!(screen.is_busy());
        assert_eq!(screen.busy_kind, BusyKind::Waiting);
    }

    /// The retry row leads with the turn's own error text, not the core's
    /// generic `Turn error` label: a 429 body and a dropped socket need to read
    /// differently to be worth anything.
    #[test]
    fn retry_row_shows_the_turn_error_not_the_kind_label() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::RetryScheduled {
            reason: "Turn error".into(),
            message: "429 rate limit exceeded".into(),
            attempt: 1,
            max_attempts: 3,
            delay_ms: 2_000,
        });
        let buf = draw(&screen, 100, 24);
        let (_, text) = find_row(&buf, "Retry in");
        assert!(
            text.contains("429 rate limit exceeded. Retry in 2s [1/3]"),
            "the row carries the failure: {text:?}"
        );
        assert!(
            !text.contains("Turn error"),
            "the fixed label never stands in for a real message: {text:?}"
        );
    }

    /// A provider that reports nothing leaves the short kind label in the row,
    /// with no dangling separator in front of the countdown.
    #[test]
    fn a_blank_failure_message_falls_back_to_the_kind_label() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::RetryScheduled {
            reason: "Connection reset".into(),
            message: "  \n\t ".into(),
            attempt: 2,
            max_attempts: 10,
            delay_ms: 4_000,
        });
        let buf = draw(&screen, 100, 24);
        let (_, text) = find_row(&buf, "Retry in");
        assert!(
            text.contains("Connection reset. Retry in 4s [2/10]"),
            "fallback: {text:?}"
        );
    }

    /// A multi-line provider body collapses onto the single status row, and a
    /// body longer than the row is elided without eating the countdown.
    #[test]
    fn a_long_failure_message_elides_before_the_countdown() {
        let message = format!(
            "500 Internal Server Error\n{{\"error\":{{\"message\":\"{}\"}}}}",
            "upstream failed ".repeat(20)
        );
        let buf = draw(&retry_screen_with(&message, 3, 1), 100, 24);
        let (_, text) = find_row(&buf, "Retry in");
        assert!(
            text.contains("500 Internal Server Error {"),
            "one line: {text:?}"
        );
        assert!(text.contains('…'), "elided: {text:?}");
        assert!(
            text.trim_end().ends_with("Retry in 3s [1/10]"),
            "the countdown stays whole: {text:?}"
        );
    }

    #[test]
    fn compaction_events_drive_busy_state() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Chat(ChatMessage::StreamError {
            error: "context budget exceeded — compacting session history and continuing".into(),
        }));
        assert!(!screen.is_busy());

        screen.update(SessionMessage::CompactionStarted);
        assert!(screen.is_busy());
        assert_eq!(screen.busy_kind, BusyKind::Waiting);
        assert_eq!(screen.status.as_deref(), Some("Compacting context..."));

        screen.update(SessionMessage::CompactionFinished);
        assert!(screen.is_busy());
        assert_eq!(screen.busy_kind, BusyKind::Generating);
        assert_eq!(
            screen.status.as_deref(),
            Some("Resuming after compaction...")
        );
    }

    #[test]
    fn compaction_busy_stays_armed_across_turn_reverted() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::CompactionStarted);
        screen.update(SessionMessage::CompactionFinished);

        screen.update(SessionMessage::Forked {
            session: shuvarie_core::Session::new(),
            prompt: None,
        });
        assert!(screen.is_busy());
        assert_eq!(
            screen.status.as_deref(),
            Some("Resuming after compaction...")
        );
    }

    #[test]
    fn stream_activity_after_compaction_refreshes_status() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::CompactionStarted);
        screen.update(SessionMessage::CompactionFinished);

        screen.update(SessionMessage::Chat(ChatMessage::ToolStarted {
            name: "read_file".into(),
            args: serde_json::json!({}),
            parent: None,
            call_id: None,
            waiting: false,
        }));
        assert!(screen.is_busy());
        assert_eq!(screen.busy_kind, BusyKind::Tool);
        assert_eq!(screen.status.as_deref(), Some("Calling tool: read_file"));
    }

    #[test]
    fn stream_error_after_compaction_clears_busy() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::CompactionStarted);
        screen.update(SessionMessage::CompactionFinished);
        assert!(screen.is_busy());

        screen.update(SessionMessage::Chat(ChatMessage::StreamError {
            error: "provider unreachable".into(),
        }));
        assert!(!screen.is_busy());
        assert_eq!(
            screen.status.as_deref(),
            Some("error: provider unreachable")
        );
    }

    #[test]
    fn stream_error_clears_retry() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::RetryScheduled {
            reason: "Connection reset".into(),
            message: "connection reset by peer".into(),
            attempt: 1,
            max_attempts: 10,
            delay_ms: 3_000,
        });
        screen.update(SessionMessage::Chat(ChatMessage::StreamError {
            error: "Connection reset".into(),
        }));
        assert!(screen.retry.is_none());
        assert!(!screen.is_busy());
        assert_eq!(screen.status.as_deref(), Some("error: Connection reset"));
    }

    #[test]
    fn reset_and_turn_reverted_clear_retry() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::RetryScheduled {
            reason: "Connection reset".into(),
            message: "connection reset by peer".into(),
            attempt: 1,
            max_attempts: 10,
            delay_ms: 3_000,
        });
        screen.update(SessionMessage::Reset);
        assert!(screen.retry.is_none());

        screen.update(SessionMessage::RetryScheduled {
            reason: "Connection reset".into(),
            message: "connection reset by peer".into(),
            attempt: 2,
            max_attempts: 10,
            delay_ms: 5_000,
        });
        screen.update(SessionMessage::Forked {
            session: shuvarie_core::Session::new(),
            prompt: None,
        });
        assert!(screen.retry.is_none());
    }

    fn queued(content: &str) -> SessionMessage {
        SessionMessage::Chat(ChatMessage::SteeredQueued {
            content: content.into(),
        })
    }

    #[test]
    fn alt_up_maps_recall_and_alt_shift_up_stacks() {
        let screen = SessionScreen::new();
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Up, Modifiers::ALT)),
            Some(SessionMessage::RecallSteered { stacked: false })
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(
                KeyCode::Up,
                Modifiers::ALT | Modifiers::SHIFT
            )),
            Some(SessionMessage::RecallSteered { stacked: true })
        ));
    }

    #[test]
    fn configured_keys_rebind_session_chords_and_footer_hints() {
        let mut keys = shuvarie_core::KeysConfig::default();
        for (action, chord) in [
            (KeyAction::AttachClipboard, "F5"),
            (KeyAction::ToggleDrawer, "F6"),
            (KeyAction::SidebarToggle, "F7"),
            (KeyAction::RecallSteered, "F8"),
            (KeyAction::CommandMenu, "Ctrl+K"),
        ] {
            keys.set(action, vec![shuvarie_core::KeyChord::parse(chord).unwrap()]);
        }
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::SetKeyMap {
            keys: KeyMap::new(keys),
        });

        // The old Ctrl+Shift+V no longer attaches the clipboard (it stays the
        // composer's half-page scroll); F5 does.
        let old_attach = KeyEvent::new(KeyCode::Char('v'), Modifiers::CONTROL | Modifiers::SHIFT);
        assert!(!matches!(
            screen.map_event(&old_attach),
            Some(SessionMessage::AttachClipboard)
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Function(5), Modifiers::NONE)),
            Some(SessionMessage::AttachClipboard)
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Function(6), Modifiers::NONE)),
            Some(SessionMessage::Chat(ChatMessage::ToggleLastTool))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Function(7), Modifiers::NONE)),
            Some(SessionMessage::Sidebar(SidebarMessage::Toggle))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Function(8), Modifiers::NONE)),
            Some(SessionMessage::RecallSteered { stacked: false })
        ));
        assert!(!matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('w'), Modifiers::CONTROL)),
            Some(SessionMessage::Sidebar(SidebarMessage::Toggle))
        ));

        // The footer hints follow the configured bindings.
        screen.update(queued("steered"));
        let buf = draw(&screen, 100, 24);
        let (_, footer) = find_row(&buf, hint_label("Ctrl+K").as_ref());
        assert!(footer.contains("commands"), "footer: {footer:?}");
        assert!(
            footer.contains(hint_label("F8").as_ref()),
            "footer: {footer:?}"
        );
        assert!(footer.contains("recall steered"), "footer: {footer:?}");
        assert!(
            !footer.contains(hint_label("Ctrl+M").as_ref()),
            "old chord is gone: {footer:?}"
        );
    }

    #[test]
    fn recall_steered_requests_recall_effect() {
        let mut screen = SessionScreen::new();
        assert!(matches!(
            screen.update(SessionMessage::RecallSteered { stacked: false }),
            Some(SessionEffect::RecallSteered { stacked: false })
        ));
    }

    #[test]
    fn steered_recall_overwrites_input() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set("draft text");
        screen.update(queued("steered one"));
        screen.update(SessionMessage::SteeredRecalled {
            stacked: false,
            content: Some("steered one".into()),
        });
        assert_eq!(screen.input.buffer.value, "steered one");
        assert!(!screen.chat.has_steered());
    }

    #[test]
    fn steered_stacked_recall_prepends_with_blank_lines() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set("draft text");
        screen.update(queued("first"));
        screen.update(queued("second"));
        screen.update(SessionMessage::SteeredRecalled {
            stacked: true,
            content: Some("first".into()),
        });
        assert_eq!(screen.input.buffer.value, "first\n\ndraft text");
        assert!(screen.chat.has_steered());

        screen.update(SessionMessage::SteeredRecalled {
            stacked: true,
            content: Some("second".into()),
        });
        assert_eq!(screen.input.buffer.value, "second\n\nfirst\n\ndraft text");
        assert!(!screen.chat.has_steered());
    }

    #[test]
    fn steered_stacked_recall_into_empty_input_has_no_leading_blank_lines() {
        let mut screen = SessionScreen::new();
        screen.update(queued("solo"));
        screen.update(SessionMessage::SteeredRecalled {
            stacked: true,
            content: Some("solo".into()),
        });
        assert_eq!(screen.input.buffer.value, "solo");
    }

    #[test]
    fn steered_recall_with_empty_queue_is_a_noop() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set("draft text");
        screen.update(SessionMessage::SteeredRecalled {
            stacked: false,
            content: None,
        });
        assert_eq!(screen.input.buffer.value, "draft text");
    }

    #[test]
    fn steered_recall_stashes_displaced_draft() {
        let mut screen = SessionScreen::new();
        screen.input.width.set(40);
        screen.input.buffer.set("draft text");
        screen.update(queued("steered one"));
        screen.update(SessionMessage::SteeredRecalled {
            stacked: false,
            content: Some("steered one".into()),
        });
        assert_eq!(screen.input.buffer.value, "steered one");
        screen.input.update(TextAreaMessage::CursorUp);
        assert_eq!(screen.input.buffer.value, "draft text");
    }

    #[test]
    fn turn_reverted_recalls_undone_prompt_into_input() {
        let mut screen = SessionScreen::new();
        screen.input.width.set(40);
        screen.input.buffer.set("in-progress draft");
        screen.update(SessionMessage::Forked {
            session: shuvarie_core::Session::new(),
            prompt: Some("undone prompt".into()),
        });
        assert_eq!(screen.input.buffer.value, "undone prompt");
        screen.input.update(TextAreaMessage::CursorUp);
        assert_eq!(screen.input.buffer.value, "in-progress draft");

        screen.input.buffer.set("other draft");
        screen.update(SessionMessage::Forked {
            session: shuvarie_core::Session::new(),
            prompt: None,
        });
        assert_eq!(screen.input.buffer.value, "other draft");
    }

    #[test]
    fn plain_submit_records_prompt_history() {
        let mut screen = SessionScreen::new();
        screen.input.width.set(40);
        screen.input.buffer.set("first");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        screen.input.buffer.set("second");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        screen.input.buffer.set("draft");
        screen.input.update(TextAreaMessage::CursorUp);
        assert_eq!(screen.input.buffer.value, "second");
        screen.input.update(TextAreaMessage::CursorUp);
        assert_eq!(screen.input.buffer.value, "first");
        screen.input.update(TextAreaMessage::CursorDown);
        assert_eq!(screen.input.buffer.value, "second");
        screen.input.update(TextAreaMessage::CursorDown);
        assert_eq!(screen.input.buffer.value, "draft");
    }

    #[test]
    fn bash_and_slash_submits_skip_prompt_history() {
        let mut screen = SessionScreen::new();
        screen.input.width.set(40);
        screen.input.buffer.set("!ls");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        screen.input.buffer.set("/quit");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        assert!(
            !screen.input.wants_recall_up(),
            "bash and slash submits skip prompt history"
        );
    }

    #[test]
    fn ctrl_p_n_recall_only_when_stacks_hold_entries() {
        let mut screen = SessionScreen::new();
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('p'), Modifiers::CONTROL)),
            Some(SessionMessage::Chat(ChatMessage::ScrollUp))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL)),
            Some(SessionMessage::Chat(ChatMessage::ScrollDown))
        ));

        screen.input.width.set(40);
        screen.input.remember_sent("sent");
        screen.input.buffer.set("draft");
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('p'), Modifiers::CONTROL)),
            Some(SessionMessage::Text(TextAreaMessage::CursorUp))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL)),
            Some(SessionMessage::Chat(ChatMessage::ScrollDown))
        ));
        screen.input.update(TextAreaMessage::CursorUp);
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('n'), Modifiers::CONTROL)),
            Some(SessionMessage::Text(TextAreaMessage::CursorDown))
        ));
    }

    #[test]
    fn ctrl_v_and_alt_v_half_page_the_chat() {
        let mut screen = SessionScreen::new();
        screen.input.width.set(40);
        screen.input.buffer.set("draft");
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('v'), Modifiers::CONTROL)),
            Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('v'), Modifiers::ALT)),
            Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageUp))
        ));
        assert_eq!(
            screen.input.buffer.value, "draft",
            "no leak into the prompt"
        );

        // The search tooltip keeps the half-page chords reachable, the way it
        // does for Ctrl+N/Ctrl+P.
        screen.open_search(Some("needle"));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Char('v'), Modifiers::CONTROL)),
            Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
        ));
        assert_eq!(screen.search.needle().as_deref(), Some("needle"));
    }

    #[test]
    fn plain_up_down_route_to_input_when_stacks_hold_entries() {
        let mut screen = SessionScreen::new();
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Up, Modifiers::empty())),
            Some(SessionMessage::Chat(ChatMessage::ScrollUp))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Down, Modifiers::empty())),
            Some(SessionMessage::Chat(ChatMessage::ScrollDown))
        ));

        screen.input.remember_sent("sent");
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Up, Modifiers::empty())),
            Some(SessionMessage::Text(TextAreaMessage::CursorUp))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Down, Modifiers::empty())),
            Some(SessionMessage::Chat(ChatMessage::ScrollDown))
        ));
        screen.input.update(TextAreaMessage::CursorUp);
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Down, Modifiers::empty())),
            Some(SessionMessage::Text(TextAreaMessage::CursorDown))
        ));
    }

    #[test]
    fn turn_started_renders_user_turn_and_busy() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::TurnStarted {
            content: "hello".into(),
            attachments: Vec::new(),
            steered: false,
        });
        assert!(screen.is_busy());
        assert_eq!(screen.busy_kind, BusyKind::Initializing);
        assert_eq!(screen.status.as_deref(), Some("Initializing..."));
        assert!(screen.chat.has_messages());
    }

    #[test]
    fn turn_started_status_row_leads_with_the_initializing_spinner() {
        let _guard = crate::tui::theme::lock_for_tests();
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::TurnStarted {
            content: "hello".into(),
            attachments: Vec::new(),
            steered: false,
        });
        let buf = draw(&screen, 80, 24);
        let (y, _) = find_row(&buf, "Initializing...");
        let status = content_row_text(&buf, y);
        assert!(!status.contains("Thinking..."), "status row: {status:?}");
        let spinner = super::super::spinner::initializing_spinner();
        assert!(
            status.starts_with(spinner.content.as_ref()),
            "status row must lead with the initializing spinner: {status:?}"
        );
        assert_eq!(
            buf[(31, y)].fg,
            theme::accent(),
            "the spinner renders in the accent color"
        );
    }

    #[test]
    fn turn_started_with_attachments_requests_media_and_renders_the_strip() {
        let attachment = shuvarie_llm::Attachment {
            kind: shuvarie_llm::AttachmentKind::Image,
            name: "shot.png".into(),
            media_type: "image/png".into(),
            size: 4096,
            sha256: "sha_turn".into(),
        };
        let mut screen = SessionScreen::new();
        let effect = screen.update(SessionMessage::TurnStarted {
            content: "what is this".into(),
            attachments: vec![attachment],
            steered: false,
        });
        assert_eq!(
            effect,
            Some(SessionEffect::LoadMedia {
                hashes: vec!["sha_turn".into()]
            }),
            "the turn's image is requested from core"
        );
        let render = |screen: &SessionScreen| {
            super::chat::tests::render_turn_lines(&screen.chat, Some(0), 60).unwrap()
        };
        let lines = render(&screen);
        assert!(lines.contains("shot.png"), "the strip renders: {lines:?}");
    }

    #[test]
    fn turn_started_steered_drops_first_queued_entry() {
        let mut screen = SessionScreen::new();
        screen.update(queued("one"));
        screen.update(queued("two"));
        screen.update(SessionMessage::TurnStarted {
            content: "one".into(),
            attachments: Vec::new(),
            steered: true,
        });
        assert!(screen.chat.has_steered(), "one entry should remain");
        assert!(screen.is_busy());
    }

    #[test]
    fn steered_cleared_event_empties_display() {
        let mut screen = SessionScreen::new();
        screen.update(queued("one"));
        screen.update(queued("two"));
        screen.update(SessionMessage::Chat(ChatMessage::SteeredCleared));
        assert!(!screen.chat.has_steered());
    }

    #[test]
    fn steered_prompts_render_in_chat_pane() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Chat(ChatMessage::BeginUserTurn {
            content: "running task".into(),
            attachments: Vec::new(),
        }));
        screen.update(SessionMessage::Chat(ChatMessage::SteeredQueued {
            content: "queued prompt".into(),
        }));
        let buf = draw(&screen, 100, 24);
        let (_, header) = find_row(&buf, "steered");
        assert!(
            header.contains("sends after the current action"),
            "header: {header:?}"
        );
        let (_, body) = find_row(&buf, "queued prompt");
        assert!(!body.is_empty());
    }

    #[test]
    fn footer_hints_recall_when_steered_present() {
        let mut screen = SessionScreen::new();
        let buf = draw(&screen, 100, 24);
        assert!(!row_text(&buf, buf.area().height - 1).contains("recall"));

        screen.update(queued("one"));
        let buf = draw(&screen, 100, 24);
        let (_, footer) = find_row(&buf, "recall steered");
        assert!(
            footer.contains(hint_label("Alt+↑").as_ref()),
            "footer: {footer:?}"
        );
    }

    #[test]
    fn bash_mode_submit_strips_prefix_and_runs_local() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set("!cargo build --release");
        assert!(screen.is_bash_mode());
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::RunBash { command })
                if command == "cargo build --release"
        ));
        assert!(screen.input.buffer.value.is_empty());
        assert!(!screen.chat.has_messages(), "bash runs never create turns");
    }

    #[test]
    fn bash_mode_submit_trims_after_bang() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set("!  ls -la\n");
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::RunBash { command }) if command == "ls -la"
        ));
    }

    #[test]
    fn bash_mode_bare_exclamation_is_ignored() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set("!");
        assert!(screen.is_bash_mode());
        assert!(
            screen
                .update(SessionMessage::Text(TextAreaMessage::Submit))
                .is_none()
        );
    }

    #[test]
    fn plain_submit_still_sends_message() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set("hello agent");
        assert!(!screen.is_bash_mode());
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::SendMessage { content, .. })
                if content == "hello agent"
        ));
    }

    /// A temp git worktree with one committed file, installed as the screen's
    /// workspace (the directory the unstaged-files guard asks `git` about).
    fn repo_screen() -> (tempfile::TempDir, SessionScreen) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(path)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "shuvarie"]);
        git(&["config", "user.email", "shuvarie@example.invalid"]);
        // A global `commit.gpgsign #true` must not make these throwaway commits
        // ask gpg for a passphrase.
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("tracked.txt"), "one\n").expect("write");
        git(&["add", "--all"]);
        git(&["commit", "-qm", "init"]);

        let mut screen = SessionScreen::new();
        screen.sidebar.update(SidebarMessage::SetWorkspace {
            workspace: WorkspaceInfo {
                path: path.to_path_buf(),
                home: None,
                branch: Some("main".into()),
            },
        });
        (dir, screen)
    }

    #[test]
    fn unstaged_files_hold_a_new_prompt_and_escape_hands_it_back() {
        let (dir, mut screen) = repo_screen();
        std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
        screen.pending.push(PendingAttachment {
            path: "notes.txt".into(),
            origin: PendingOrigin::Dropped,
            probe: None,
        });

        screen.input.buffer.set("hello agent");
        assert!(
            screen
                .update(SessionMessage::Text(TextAreaMessage::Submit))
                .is_none(),
            "the submit is held, not sent"
        );
        assert!(screen.unstaged.active());
        assert_eq!(
            screen.input.buffer.value, "",
            "the submit consumed the buffer"
        );
        assert_eq!(screen.pending.len(), 1, "the chips stay in the strip");

        assert!(
            screen
                .update(SessionMessage::Unstaged(UnstagedMessage::Abort))
                .is_none()
        );
        assert!(!screen.unstaged.active());
        assert_eq!(
            screen.input.buffer.value, "hello agent",
            "aborting hands the text back to the composer"
        );
        assert_eq!(screen.pending.len(), 1, "and keeps the attachments");
    }

    #[test]
    fn a_clean_worktree_sends_straight_through() {
        let (_dir, mut screen) = repo_screen();
        screen.input.buffer.set("hello agent");
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::SendMessage { content, .. }) if content == "hello agent"
        ));
        assert!(!screen.unstaged.active());
    }

    #[test]
    fn a_busy_agent_steers_instead_of_asking_about_the_worktree() {
        let (dir, mut screen) = repo_screen();
        std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
        screen.update(SessionMessage::RetryScheduled {
            reason: "overloaded".into(),
            message: "503 Service Unavailable: overloaded".into(),
            attempt: 1,
            max_attempts: 3,
            delay_ms: 1_000,
        });
        assert!(screen.is_busy());

        screen.input.buffer.set("hello agent");
        assert!(
            matches!(
                screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
                Some(SessionEffect::SendMessage { .. })
            ),
            "a steered submit leaves the worktree alone"
        );
        assert!(!screen.unstaged.active());
    }

    #[test]
    fn continue_anyway_sends_and_leaves_the_worktree_dirty() {
        let (dir, mut screen) = repo_screen();
        std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
        screen.input.buffer.set("hello agent");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));

        assert!(matches!(
            screen.update(SessionMessage::Unstaged(UnstagedMessage::Continue)),
            Some(SessionEffect::SendMessage { content, .. }) if content == "hello agent"
        ));
        assert_eq!(git_status::unstaged(dir.path()).len(), 1);
    }

    #[test]
    fn slash_guard_send_anyway_still_warns_about_unstaged_files() {
        let (dir, mut screen) = repo_screen();
        std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");

        // A colon-prefixed submit that matches no command: the slash guardrail
        // takes it first.
        screen.input.buffer.set(":nonexistent-command");
        assert!(
            screen
                .update(SessionMessage::Text(TextAreaMessage::Submit))
                .is_none()
        );
        assert!(screen.slash_guard.active());
        assert!(!screen.unstaged.active());

        // "Send anyway" satisfies the slash guardrail, not the worktree one: the
        // prompt comes up, and only its own answer sends the held text.
        assert!(
            screen
                .update(SessionMessage::SlashGuard(SlashGuardMessage::Send))
                .is_none()
        );
        assert!(!screen.slash_guard.active());
        assert!(
            screen.unstaged.active(),
            "the worktree warning still comes up"
        );

        assert!(matches!(
            screen.update(SessionMessage::Unstaged(UnstagedMessage::Continue)),
            Some(SessionEffect::SendMessage { content, .. })
                if content == ":nonexistent-command"
        ));
    }

    #[test]
    fn a_menu_launched_custom_command_answers_the_unstaged_prompt() {
        let (dir, mut screen) = repo_screen();
        let (_command_dir, command) = custom_command_fixture(
            "commit",
            "---\nmodel: openai/gpt-test\n---\n\nCommit with {{arguments}} please\n",
        );
        screen.update(SessionMessage::SetCustomCommands {
            commands: vec![command],
        });
        std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");

        // The Ctrl+M menu launches a model turn without a composer submit, so
        // it has to answer the prompt on its own.
        assert!(
            screen
                .update(SessionMessage::RunCustomCommand {
                    name: "commit".into(),
                })
                .is_none()
        );
        assert!(screen.unstaged.active());

        // The turn is held resolved: the template expanded once, and the
        // command's model override is still riding it.
        match screen.update(SessionMessage::Unstaged(UnstagedMessage::Stage)) {
            Some(SessionEffect::SendMessage { content, model, .. }) => {
                assert_eq!(content, "Commit with  please");
                assert_eq!(model.as_deref(), Some("openai/gpt-test"));
            }
            other => panic!("expected the held custom command to send, got {other:?}"),
        }
        assert!(git_status::unstaged(dir.path()).is_empty());
    }

    #[test]
    fn a_typed_custom_command_keeps_its_model_override_across_the_prompt() {
        let (dir, mut screen) = repo_screen();
        let (_command_dir, command) = custom_command_fixture(
            "commit",
            "---\nmodel: openai/gpt-test\n---\n\nCommit with {{arguments}} please\n",
        );
        screen.update(SessionMessage::SetCustomCommands {
            commands: vec![command],
        });
        std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");

        screen.input.buffer.set("/commit tidy the tests");
        assert!(
            screen
                .update(SessionMessage::Text(TextAreaMessage::Submit))
                .is_none()
        );
        assert!(screen.unstaged.active());

        match screen.update(SessionMessage::Unstaged(UnstagedMessage::Continue)) {
            Some(SessionEffect::SendMessage { content, model, .. }) => {
                assert_eq!(content, "Commit with tidy the tests please");
                assert_eq!(model.as_deref(), Some("openai/gpt-test"));
            }
            other => panic!("expected the held custom command to send, got {other:?}"),
        }
    }

    #[test]
    fn staging_clears_the_worktree_and_sends() {
        let (dir, mut screen) = repo_screen();
        std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
        std::fs::write(dir.path().join("untracked.txt"), "new\n").expect("write");
        screen.input.buffer.set("hello agent");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));

        assert!(matches!(
            screen.update(SessionMessage::Unstaged(UnstagedMessage::Stage)),
            Some(SessionEffect::SendMessage { content, .. }) if content == "hello agent"
        ));
        assert!(
            git_status::unstaged(dir.path()).is_empty(),
            "everything is staged before the turn starts"
        );
    }

    #[test]
    fn the_prompt_paints_the_warning_files_and_bindings() {
        let (dir, mut screen) = repo_screen();
        std::fs::write(dir.path().join("tracked.txt"), "two\n").expect("write");
        screen.input.buffer.set("hello agent");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));

        let buf = draw(&screen, 80, 24);
        assert!(
            find_row(&buf, "Unstaged changes")
                .1
                .contains("Unstaged changes"),
            "dialog title paints"
        );
        assert!(
            find_row(&buf, "1 file is not staged")
                .1
                .contains("1 file is not staged"),
            "the warning names the count"
        );
        assert!(find_row(&buf, "tracked.txt").1.contains("tracked.txt"));
        let (_, footer) = find_row(&buf, "stage & send");
        assert!(footer.contains("send anyway"), "bindings: {footer:?}");
        assert!(!footer.contains("stash"), "bindings: {footer:?}");
    }

    fn custom_command_fixture(
        name: &str,
        contents: &str,
    ) -> (tempfile::TempDir, shuvarie_core::CustomCommand) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        std::fs::create_dir_all(&path).expect("mkdir");
        std::fs::write(path.join("command.md"), contents).expect("write");
        let command = shuvarie_core::CustomCommand {
            name: name.to_string(),
            title: name.to_string(),
            model: Some("openai/gpt-test".to_string()),
            path: path.clone(),
        };
        (dir, command)
    }

    #[test]
    fn custom_command_submit_expands_template_and_model() {
        let (_dir, command) = custom_command_fixture(
            "commit",
            "---\ntitle: Commit\nmodel: anthropic/claude-x\n---\n\nCommit with {{arguments}} please\n",
        );
        let mut screen = SessionScreen::new();
        let effect = screen.update(SessionMessage::SetCustomCommands {
            commands: vec![command],
        });
        assert!(effect.is_none());
        screen.input.buffer.set("/commit tidy the tests");
        match screen.update(SessionMessage::Text(TextAreaMessage::Submit)) {
            Some(SessionEffect::SendMessage { content, model, .. }) => {
                assert_eq!(content, "Commit with tidy the tests please");
                assert_eq!(model.as_deref(), Some("openai/gpt-test"));
            }
            other => panic!("expected a custom command send, got {other:?}"),
        }
    }

    #[test]
    fn custom_command_submit_without_args_clears_placeholder() {
        let (_dir, command) = custom_command_fixture(
            "commit",
            "---\nmodel: openai/gpt-test\n---\n\nCommit with {{arguments}} please\n",
        );
        let mut screen = SessionScreen::new();
        let effect = screen.update(SessionMessage::SetCustomCommands {
            commands: vec![command],
        });
        assert!(effect.is_none());
        screen.input.buffer.set("/commit");
        match screen.update(SessionMessage::Text(TextAreaMessage::Submit)) {
            Some(SessionEffect::SendMessage { content, model, .. }) => {
                assert_eq!(content, "Commit with  please");
                assert_eq!(model.as_deref(), Some("openai/gpt-test"));
            }
            other => panic!("expected a custom command send, got {other:?}"),
        }
    }

    #[test]
    fn custom_command_submit_appends_args_without_placeholder() {
        let (_dir, command) = custom_command_fixture("review", "Review it\n");
        let mut screen = SessionScreen::new();
        let effect = screen.update(SessionMessage::SetCustomCommands {
            commands: vec![command],
        });
        assert!(effect.is_none());
        screen.input.buffer.set("/review focus on the TUI");
        match screen.update(SessionMessage::Text(TextAreaMessage::Submit)) {
            Some(SessionEffect::SendMessage { content, .. }) => {
                assert_eq!(content, "Review it\n\nfocus on the TUI");
            }
            other => panic!("expected a custom command send, got {other:?}"),
        }
    }

    #[test]
    fn unknown_colon_command_is_held_by_the_guardrail() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set(":nonexistent-command");
        assert!(
            screen
                .update(SessionMessage::Text(TextAreaMessage::Submit))
                .is_none(),
            "an unmatched colon command is held instead of sent"
        );
        assert!(screen.slash_guard.active());
        assert!(screen.input.buffer.value.is_empty());
        assert!(matches!(
            screen.update(SessionMessage::SlashGuard(SlashGuardMessage::Send)),
            Some(SessionEffect::SendMessage { content, .. })
                if content == ":nonexistent-command"
        ));
        assert!(!screen.slash_guard.active());
    }

    #[test]
    fn an_absolute_path_prompt_sends_without_confirmation() {
        // Only the beginning is checked, and a leading `/` never holds: a prompt
        // that opens with an absolute path is prose even when its first word
        // would have been a plausible command name.
        for content in ["/tmp/shots is stale", "/tmp/shots", "/home/me/notes.md"] {
            let mut screen = SessionScreen::new();
            screen.input.buffer.set(content);
            assert!(
                matches!(
                    screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
                    Some(SessionEffect::SendMessage { content: sent, .. }) if sent == content
                ),
                "{content} sends straight through"
            );
            assert!(!screen.slash_guard.active(), "{content} was not held");
        }
    }

    #[test]
    fn escaped_prefix_still_sends_literally() {
        let mut screen = SessionScreen::new();
        // `//` escapes the trigger: explicit prose, not a command attempt.
        screen.input.buffer.set("//not-a-command");
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::SendMessage { content, .. }) if content == "/not-a-command"
        ));
        assert!(!screen.slash_guard.active());
    }

    #[test]
    fn guardrail_holds_colon_command_and_escape_puts_it_back() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set(":maybe a command");
        assert!(
            screen
                .update(SessionMessage::Text(TextAreaMessage::Submit))
                .is_none()
        );
        assert!(screen.slash_guard.active());
        assert!(
            screen
                .update(SessionMessage::SlashGuard(SlashGuardMessage::Edit))
                .is_none()
        );
        assert!(!screen.slash_guard.active());
        assert_eq!(screen.input.buffer.value, ":maybe a command");
        // The restored text is held again on the next submit (nothing latches).
        assert!(
            screen
                .update(SessionMessage::Text(TextAreaMessage::Submit))
                .is_none()
        );
        assert!(screen.slash_guard.active());
    }

    #[test]
    fn guardrail_prompt_owns_enter_and_escape() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set(":nope");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Enter, Modifiers::empty())),
            Some(SessionMessage::SlashGuard(SlashGuardMessage::Send))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::new(KeyCode::Escape, Modifiers::empty())),
            Some(SessionMessage::SlashGuard(SlashGuardMessage::Edit))
        ));
        assert!(
            screen
                .map_event(&KeyEvent::new(KeyCode::Char('x'), Modifiers::empty()))
                .is_none(),
            "the prompt is modal: other keys are swallowed"
        );
    }

    #[test]
    fn guardrail_edit_keeps_a_dropped_attachment() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Attach {
            path: "notes.md".into(),
        });
        assert_eq!(screen.pending.len(), 1);
        screen.input.buffer.set(":maybe");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        assert!(screen.slash_guard.active());
        screen.update(SessionMessage::SlashGuard(SlashGuardMessage::Edit));
        assert_eq!(screen.input.buffer.value, ":maybe");
        assert_eq!(
            screen
                .pending
                .iter()
                .map(|a| a.path.as_str())
                .collect::<Vec<_>>(),
            vec!["notes.md"],
            "an aborted send keeps its attachment"
        );
    }

    #[test]
    fn guardrail_prompt_renders_in_the_input_area() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set(":nope");
        screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        let buf = draw(&screen, 100, 24);
        let (_, title) = find_row(&buf, "invalid command");
        assert!(title.contains("This might be an invalid command"));
        let (_, preview) = find_row(&buf, ":nope");
        assert!(preview.contains(":nope"), "held text: {preview:?}");
        let (_, footer) = find_row(&buf, "send anyway");
        assert!(footer.contains("Enter send anyway"), "footer: {footer:?}");
    }

    #[test]
    fn custom_command_with_builtin_name_needs_custom_prefix() {
        let (_dir, command) = custom_command_fixture("model", "Override the model\n");
        let mut screen = SessionScreen::new();
        let effect = screen.update(SessionMessage::SetCustomCommands {
            commands: vec![command],
        });
        assert!(effect.is_none());
        // `/model` stays the builtin (the model picker); the custom command
        // answers to `/custom:model`.
        screen.input.buffer.set("/model");
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::RunCommand { .. })
        ));
        screen.input.buffer.set("/custom:model");
        match screen.update(SessionMessage::Text(TextAreaMessage::Submit)) {
            Some(SessionEffect::SendMessage { content, .. }) => {
                assert_eq!(content, "Override the model");
            }
            other => panic!("expected a custom command send, got {other:?}"),
        }
    }
    #[test]
    fn slash_menu_runs_custom_command() {
        let (_dir, command) = custom_command_fixture("commit", "Commit {{arguments}}\n");
        let mut screen = SessionScreen::new();
        let effect = screen.update(SessionMessage::SetCustomCommands {
            commands: vec![command],
        });
        assert!(effect.is_none());
        let effect = screen.update(SessionMessage::RunCustomCommand {
            name: "commit".into(),
        });
        assert!(matches!(effect, Some(SessionEffect::SendMessage { .. })));
    }

    #[test]
    fn footer_shows_run_hint_in_bash_mode() {
        let mut screen = SessionScreen::new();
        for c in "!echo hi".chars() {
            screen.update(SessionMessage::Text(TextAreaMessage::Input(c)));
        }
        let buf = draw(&screen, 100, 24);
        let input = screen.input_area.get();
        assert_eq!(
            buf[(input.x + 3, input.y + 1)].fg,
            theme::accent(),
            "the prompt text takes the accent in bash mode"
        );
        let (_, footer) = find_row(&buf, "Enter");
        assert!(footer.contains("run"), "footer: {footer:?}");
        assert!(!footer.contains("send"), "footer: {footer:?}");
    }

    #[test]
    fn bash_events_open_the_popup_and_escape_dismisses_it() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Bash(BashMessage::Started {
            id: 7,
            command: "cargo build".into(),
        }));
        assert!(screen.bash.open());
        assert!(screen.bash.running());

        screen.update(SessionMessage::Bash(BashMessage::Output {
            id: 7,
            stdout: "Compiling…".into(),
            stderr: String::new(),
        }));
        let buf = draw(&screen, 100, 24);
        let (_, header) = find_row(&buf, "$ cargo build");
        let (_, body) = find_row(&buf, "Compiling");
        assert!(body < header, "output rows render below the command header");

        screen.update(SessionMessage::Bash(BashMessage::Finished {
            id: 7,
            ok: true,
            exit: Some(0),
            stdout: "done".into(),
            stderr: String::new(),
            duration_ms: 120,
        }));
        assert!(screen.bash.open(), "finished run stays visible");

        screen.update(SessionMessage::Bash(BashMessage::Dismiss));
        assert!(!screen.bash.open());
    }

    #[test]
    fn wheel_routes_to_the_popup_over_it_and_leaves_it_elsewhere() {
        let mut screen = SessionScreen::new();
        let body: String = (1..=40).map(|i| format!("line {i}\n")).collect();
        screen.update(SessionMessage::Bash(BashMessage::Started {
            id: 7,
            command: "seq 40".into(),
        }));
        screen.update(SessionMessage::Bash(BashMessage::Output {
            id: 7,
            stdout: body,
            stderr: String::new(),
        }));
        draw(&screen, 100, 30);
        let input_area = screen.input_area.get();
        let history_area = screen.history_area.get();
        let popup = screen
            .bash
            .rect_for(history_area, input_area)
            .expect("popup is on screen");
        assert!(screen.bash.follow.get(), "the tail is followed by default");

        let inside =
            ratatui::layout::Position::new(popup.x + popup.width / 2, popup.y + popup.height / 2);
        for _ in 0..30 {
            screen.update(SessionMessage::Wheel {
                up: true,
                column: inside.x,
                row: inside.y,
            });
        }
        assert!(
            !screen.bash.follow.get(),
            "wheeling up over the popup scrolls it"
        );
        assert_eq!(screen.bash.scroll.get(), 0);

        let buf = draw(&screen, 100, 30);
        let popup_area = screen
            .bash
            .rect_for(history_area, input_area)
            .expect("popup is on screen");
        let (help, _) = find_row(&buf, "dismiss");
        assert!(
            help >= popup_area.y && help < popup_area.y + popup_area.height,
            "the help line renders inside the popup (row {help})"
        );

        let outside = ratatui::layout::Position::new(input_area.x + 1, input_area.y);
        assert!(
            !popup.contains(outside),
            "the probe point sits below the popup"
        );
        for _ in 0..3 {
            screen.update(SessionMessage::Wheel {
                up: true,
                column: outside.x,
                row: outside.y,
            });
        }
        assert_eq!(
            screen.bash.scroll.get(),
            0,
            "a wheel elsewhere never moves the popup"
        );
        assert!(!screen.bash.follow.get());
    }

    #[test]
    fn escape_reaches_the_bash_popup_before_the_input() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Bash(BashMessage::Started {
            id: 0,
            command: "ls".into(),
        }));
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::Bash(BashMessage::Dismiss))
        ));
    }

    fn streaming_screen() -> SessionScreen {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::TurnStarted {
            content: "hi".into(),
            attachments: Vec::new(),
            steered: false,
        });
        screen.update(SessionMessage::Chat(ChatMessage::TokenReceived {
            content: "answer".into(),
        }));
        screen
    }

    #[test]
    fn double_escape_while_streaming_requests_cancel() {
        let mut screen = streaming_screen();
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::EscapePressed)
        ));
        screen.update(SessionMessage::EscapePressed);
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::CancelRequested)
        ));
        assert!(matches!(
            screen.update(SessionMessage::CancelRequested),
            Some(SessionEffect::CancelStream)
        ));
        assert!(screen.last_escape.is_none(), "window closes after a cancel");
    }

    #[test]
    fn single_escape_while_streaming_does_not_cancel() {
        let screen = streaming_screen();
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::EscapePressed)
        ));
    }

    #[test]
    fn focus_shifts_between_the_composer_and_chat_blocks() {
        let mut screen = streaming_screen();
        assert_eq!(screen.focus, Focus::Input);
        let msg = screen
            .map_event(&KeyCode::Tab.into())
            .expect("Tab maps to focus shift");
        assert!(matches!(msg, SessionMessage::Focus(FocusMessage::Chat)));
        screen.update(msg);
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
        // Up walks the chat blocks; Down past the newest block returns to the
        // composer.
        let msg = screen.map_event(&KeyCode::Up.into()).unwrap();
        screen.update(msg);
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 0, block: 0 }));
        let msg = screen.map_event(&KeyCode::Down.into()).unwrap();
        screen.update(msg);
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
        let msg = screen.map_event(&KeyCode::Down.into()).unwrap();
        screen.update(msg);
        assert_eq!(screen.focus, Focus::Input);
        // Enter on a focused block requests its expand/collapse; Escape hands
        // focus back to the composer.
        screen.update(SessionMessage::Focus(FocusMessage::Chat));
        assert!(matches!(
            screen.map_event(&KeyCode::Enter.into()),
            Some(SessionMessage::Focus(FocusMessage::ToggleFocused))
        ));
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::Focus(FocusMessage::Input))
        ));
    }

    #[test]
    fn vim_keys_navigate_the_chat_blocks() {
        let mut screen = streaming_screen();
        screen.update(SessionMessage::Focus(FocusMessage::Chat));
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
        // `k` steps back a block, `j` forward.
        let msg = screen.map_event(&KeyCode::Char('k').into()).unwrap();
        assert!(matches!(
            msg,
            SessionMessage::Focus(FocusMessage::PrevBlock)
        ));
        screen.update(msg);
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 0, block: 0 }));
        let msg = screen.map_event(&KeyCode::Char('j').into()).unwrap();
        screen.update(msg);
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
        // `g` jumps to the first block, `G` back to the last.
        let msg = screen.map_event(&KeyCode::Char('g').into()).unwrap();
        assert!(matches!(
            msg,
            SessionMessage::Focus(FocusMessage::FirstBlock)
        ));
        screen.update(msg);
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 0, block: 0 }));
        let msg = screen.map_event(&KeyCode::Char('G').into()).unwrap();
        assert!(matches!(
            msg,
            SessionMessage::Focus(FocusMessage::LastBlock)
        ));
        screen.update(msg);
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 1, block: 0 }));
    }

    #[test]
    fn vim_page_scroll_keys_scroll_the_chat_while_focused() {
        let mut screen = streaming_screen();
        screen.update(SessionMessage::Focus(FocusMessage::Chat));
        let ctrl = |code| termina::event::KeyEvent::new(code, termina::event::Modifiers::CONTROL);
        assert!(matches!(
            screen.map_event(&ctrl(KeyCode::Char('d'))),
            Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
        ));
        assert!(matches!(
            screen.map_event(&ctrl(KeyCode::Char('u'))),
            Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageUp))
        ));
        assert!(matches!(
            screen.map_event(&ctrl(KeyCode::Char('f'))),
            Some(SessionMessage::Chat(ChatMessage::ScrollPageDown))
        ));
        assert!(matches!(
            screen.map_event(&ctrl(KeyCode::Char('b'))),
            Some(SessionMessage::Chat(ChatMessage::ScrollPageUp))
        ));
        assert!(matches!(
            screen.map_event(&KeyCode::PageDown.into()),
            Some(SessionMessage::Chat(ChatMessage::ScrollPageDown))
        ));
        assert!(matches!(
            screen.map_event(&KeyCode::PageUp.into()),
            Some(SessionMessage::Chat(ChatMessage::ScrollPageUp))
        ));
    }

    #[test]
    fn mouse_clicks_shift_focus_between_chat_blocks_and_input() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Chat(ChatMessage::BeginUserTurn {
            content: "focus me".into(),
            attachments: Vec::new(),
        }));
        let buf = draw(&screen, 80, 24);
        let history = screen.history_area.get();
        let row = (history.y..history.bottom())
            .find(|y| {
                (history.x..history.right())
                    .map(|x| buf[(x, *y)].symbol().to_string())
                    .collect::<String>()
                    .contains("focus me")
            })
            .expect("the prompt row is painted");
        let column = history.x + 3;
        for kind in [MouseKind::Down, MouseKind::Up] {
            screen.update(SessionMessage::Mouse { kind, column, row });
        }
        assert_eq!(screen.focus, Focus::Chat(BlockAddr { turn: 0, block: 0 }));
        let input = screen.input_area.get();
        screen.update(SessionMessage::Mouse {
            kind: MouseKind::Down,
            column: input.x + 3,
            row: input.y,
        });
        assert_eq!(screen.focus, Focus::Input);
    }

    #[test]
    fn focused_items_paint_a_left_bar() {
        let mut screen = SessionScreen::new();
        let buf = draw(&screen, 80, 24);
        let input = screen.input_area.get();
        assert_eq!(buf[(input.x, input.y)].symbol(), "│");
        assert_eq!(buf[(input.x, input.y)].fg, theme::accent());
        // The bar's column is reserved outside the text input: the composer
        // box starts one column in.
        assert_eq!(buf[(input.x + 1, input.y)].bg, theme::surface());
        assert_ne!(buf[(input.x, input.y)].bg, theme::surface());

        // Focusing the chat moves the bar from the composer to the block.
        screen.update(SessionMessage::Chat(ChatMessage::BeginUserTurn {
            content: "hello".into(),
            attachments: Vec::new(),
        }));
        screen.input.buffer.set("draft");
        screen.update(SessionMessage::Focus(FocusMessage::Chat));
        let buf = draw(&screen, 80, 24);
        let input = screen.input_area.get();
        assert_eq!(
            buf[(input.x, input.y)].symbol(),
            " ",
            "bar hidden when unfocused"
        );
        assert_eq!(
            buf[(input.x + 1, input.y)].bg,
            theme::mix(theme::surface(), theme::bg(), 0.5),
            "the unfocused composer box dims"
        );
        assert_eq!(
            buf[(input.x + 3, input.y + 1)].fg,
            theme::text_dim(),
            "unfocused content text dims"
        );
        let history = screen.history_area.get();
        let bar_col = history.x + 1;
        assert!(
            (history.y..history.bottom())
                .any(|y| buf[(bar_col, y)].symbol() == "│"
                    && buf[(bar_col, y)].fg == theme::accent()),
            "the focused chat block paints the accent bar"
        );
    }

    fn screen_with_question(streaming: bool) -> SessionScreen {
        let mut screen = if streaming {
            streaming_screen()
        } else {
            SessionScreen::new()
        };
        screen.update(SessionMessage::QuestionAsked {
            id: 7,
            questions: vec![shuvarie_core::QuestionPrompt {
                question: "Which one?".into(),
                header: "Pick".into(),
                options: vec![shuvarie_core::question::QuestionOption {
                    label: "a".into(),
                    description: String::new(),
                }],
                multiple: false,
                custom: false,
            }],
        });
        screen
    }

    #[test]
    fn escape_on_the_question_popup_interrupts_the_stream() {
        let mut screen = screen_with_question(true);
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::Question(QuestionMessage::Escape))
        ));
        // One Escape both dismisses the blocking question and cuts the turn:
        // the core's cancel path settles the pending ask on its own.
        assert!(matches!(
            screen.update(SessionMessage::Question(QuestionMessage::Escape)),
            Some(SessionEffect::CancelStream)
        ));
        assert!(!screen.question.open, "the popup closes with the interrupt");
        assert!(screen.last_escape.is_none());
    }

    #[test]
    fn escape_on_the_question_popup_dismisses_when_idle() {
        let mut screen = screen_with_question(false);
        assert!(matches!(
            screen.update(SessionMessage::Question(QuestionMessage::Escape)),
            Some(SessionEffect::AnswerQuestion {
                id: 7,
                answers: None
            })
        ));
        assert!(!screen.question.open);
    }

    #[test]
    fn passphrase_prompt_typed_answer_is_routed_back_to_the_core() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::PassphraseRequested {
            id: 9,
            prompt: "Enter passphrase:".into(),
            command: "git commit -m test".into(),
            attempt: 1,
            max_attempts: 3,
        });
        assert!(screen.passphrase.open);
        assert_eq!(screen.busy_kind, BusyKind::Idle, "bash mode stays idle");
        for c in "secret".chars() {
            assert!(matches!(
                screen.map_event(&KeyCode::Char(c).into()),
                Some(SessionMessage::Passphrase(PassphraseMessage::Input(got))) if got == c
            ));
            screen.update(SessionMessage::Passphrase(PassphraseMessage::Input(c)));
        }
        let effect = screen.update(SessionMessage::Passphrase(PassphraseMessage::Submit));
        assert!(matches!(
            effect,
            Some(SessionEffect::PassphraseAnswer { id: 9, passphrase: Some(ref p) }) if p == "secret"
        ));
        assert!(!screen.passphrase.open);
        assert_eq!(screen.busy_kind, BusyKind::Idle);
    }

    #[test]
    fn passphrase_prompt_parks_a_streaming_turn_on_waiting() {
        let mut screen = streaming_screen();
        screen.update(SessionMessage::PassphraseRequested {
            id: 11,
            prompt: "Enter passphrase:".into(),
            command: "git commit -m test".into(),
            attempt: 1,
            max_attempts: 3,
        });
        assert_eq!(screen.busy_kind, BusyKind::Waiting);
        assert_eq!(
            screen.status.as_deref(),
            Some("Waiting for GPG passphrase...")
        );
        let effect = screen.update(SessionMessage::Passphrase(PassphraseMessage::Submit));
        assert!(matches!(
            effect,
            Some(SessionEffect::PassphraseAnswer { .. })
        ));
        assert_eq!(screen.busy_kind, BusyKind::Tool);
        assert_eq!(screen.status.as_deref(), Some("Calling tool"));
    }

    #[test]
    fn escaping_the_passphrase_prompt_cancels_it() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::PassphraseRequested {
            id: 10,
            prompt: "Enter passphrase:".into(),
            command: "gpg --detach-sign".into(),
            attempt: 1,
            max_attempts: 3,
        });
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::Passphrase(PassphraseMessage::Cancel))
        ));
        let effect = screen.update(SessionMessage::Passphrase(PassphraseMessage::Cancel));
        assert!(matches!(
            effect,
            Some(SessionEffect::PassphraseAnswer {
                id: 10,
                passphrase: None
            })
        ));
        assert!(!screen.passphrase.open);
    }

    #[test]
    fn escape_window_closes_when_the_turn_ends() {
        let mut screen = streaming_screen();
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::EscapePressed)
        ));
        screen.update(SessionMessage::EscapePressed);
        screen.update(SessionMessage::Chat(ChatMessage::StreamDone));
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::EscapePressed)
        ));
    }

    #[test]
    fn escape_window_resets_when_a_new_turn_starts() {
        let mut screen = streaming_screen();
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::EscapePressed)
        ));
        screen.update(SessionMessage::EscapePressed);
        screen.update(SessionMessage::Chat(ChatMessage::StreamDone));
        screen.update(SessionMessage::TurnStarted {
            content: "next".into(),
            attachments: Vec::new(),
            steered: false,
        });
        screen.update(SessionMessage::Chat(ChatMessage::TokenReceived {
            content: "a".into(),
        }));
        assert!(matches!(
            screen.map_event(&KeyCode::Escape.into()),
            Some(SessionMessage::EscapePressed)
        ));
    }

    #[test]
    fn streaming_footer_hints_double_escape_interrupt() {
        let screen = streaming_screen();
        let buf = draw(&screen, 100, 24);
        let (_, footer) = find_row(&buf, "Esc×2");
        assert!(footer.contains("interrupt"), "footer: {footer:?}");
        assert!(
            footer.contains(&format!("{} quit", hint_label("Ctrl+C"))),
            "footer: {footer:?}"
        );
    }

    #[test]
    fn idle_footer_hints_ctrl_c_clear_with_draft() {
        let mut screen = SessionScreen::new();
        screen.input.buffer.set("draft");
        let buf = draw(&screen, 100, 24);
        let (_, footer) = find_row(&buf, hint_label("Ctrl+C").as_ref());
        assert!(footer.contains("clear"), "footer: {footer:?}");
        assert!(!footer.contains("quit"), "footer: {footer:?}");
    }

    #[test]
    fn streaming_footer_hints_ctrl_c_clear_with_draft() {
        let mut screen = streaming_screen();
        screen.input.buffer.set("draft");
        let buf = draw(&screen, 100, 24);
        let (_, footer) = find_row(&buf, hint_label("Ctrl+C").as_ref());
        assert!(footer.contains("clear"), "footer: {footer:?}");
        assert!(!footer.contains("quit"), "footer: {footer:?}");
    }

    fn info_screen() -> SessionScreen {
        let mut screen = SessionScreen::new();
        screen.sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        screen.sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .input_tokens(Some(10_100))
                .output_tokens(Some(12_300)),
            cost: 0.125,
            context_tokens: Some(84_000),
        });
        screen.sidebar.update(SidebarMessage::UpdateLsp {
            servers: vec![shuvarie_core::LspStatus {
                name: "rust-analyzer".into(),
                language: "rust".into(),
                status: shuvarie_core::ServerStatus::Running,
                diagnostics: shuvarie_core::DiagnosticCounts {
                    errors: 1,
                    warnings: 2,
                    infos: 0,
                    hints: 0,
                },
                error: None,
            }],
        });
        screen
    }

    #[test]
    fn narrow_screen_collapses_sidebar_and_shows_info_line() {
        let screen = info_screen();
        let buf = draw(&screen, 79, 24);
        let full: String = (0..24).map(|y| row_text(&buf, y)).collect();
        assert!(!full.contains("Skills"), "sidebar hidden: {full:?}");
        let (y, info) = find_row(&buf, "rust-analyzer");
        assert!(info.contains("↑10.1k ↓12.3k"), "row {y}: {info:?}");
        assert!(info.contains("84k/200k (42%)"), "row {y}: {info:?}");
        assert!(info.contains("$0.12"), "row {y}: {info:?}");
        assert!(info.contains("✗1 ⚠2"), "row {y}: {info:?}");
        let (footer_y, _) = find_row(&buf, hint_label("Ctrl+M").as_ref());
        assert_eq!(footer_y + 1, buf.area().height, "footer is the last row");
        assert_eq!(y, footer_y - 1, "info line sits between status and footer");
    }

    #[test]
    fn wide_screen_keeps_sidebar_and_skips_info_line() {
        let screen = info_screen();
        let buf = draw(&screen, 80, 24);
        let (y, _) = find_row(&buf, "rust-analyzer");
        assert!(y < 20, "LSP renders in the sidebar column: row {y}");
        let (info_y, _) = find_row(&buf, "84k/200k");
        assert_ne!(info_y, y, "window fraction lives in the sidebar panel");
        assert!(
            !row_text(&buf, buf.area().height - 2).contains("rust-analyzer"),
            "no standalone info line above the footer"
        );
        assert!(
            find_row(&buf, "Context").1.contains("Context"),
            "sidebar Context panel renders"
        );
    }

    #[test]
    fn collapsed_footer_shows_workspace_path_and_branch_on_the_right() {
        let mut screen = info_screen();
        screen.sidebar.update(SidebarMessage::SetWorkspace {
            workspace: WorkspaceInfo {
                path: "/home/user/repos/shuvarie".into(),
                home: Some("/home/user".into()),
                branch: Some("main".into()),
            },
        });
        let buf = draw(&screen, 79, 24);
        let (footer_y, footer) = find_row(&buf, hint_label("Ctrl+M").as_ref());
        assert_eq!(footer_y, buf.area().height - 1, "footer is the last row");
        assert!(
            footer.contains(&format!("{} quit", hint_label("Ctrl+C"))),
            "hints render: {footer:?}"
        );
        assert!(
            footer.contains("~/repos/shuvarie ⎇ main"),
            "path and branch render right-aligned: {footer:?}"
        );
        assert!(
            footer.trim_end().ends_with("⎇ main"),
            "path sits at the right edge: {footer:?}"
        );
    }

    #[test]
    fn wide_footer_leaves_workspace_to_the_sidebar() {
        let mut screen = info_screen();
        screen.sidebar.update(SidebarMessage::SetWorkspace {
            workspace: WorkspaceInfo {
                path: "/home/user/repos/shuvarie".into(),
                home: Some("/home/user".into()),
                branch: Some("main".into()),
            },
        });
        let buf = draw(&screen, 80, 24);
        let (footer_y, footer) = find_row(&buf, hint_label("Ctrl+M").as_ref());
        assert_eq!(footer_y, buf.area().height - 1, "footer is the last row");
        assert!(!footer.contains("⎇"), "footer stays hint-only: {footer:?}");
        let (path_y, path) = find_row(&buf, "~/repos/shuvarie");
        assert!(path_y < footer_y, "sidebar shows the path: {path:?}");
    }

    #[test]
    fn sidebar_toggle_message_flips_collapse() {
        let mut screen = SessionScreen::new();
        screen
            .sidebar
            .update(SidebarMessage::SetWidth { cols: 200 });
        assert!(!screen.sidebar.collapsed_at(200));
        screen.update(SessionMessage::Sidebar(SidebarMessage::Toggle));
        assert!(screen.sidebar.collapsed_at(200));
        screen.update(SessionMessage::Sidebar(SidebarMessage::Toggle));
        assert!(!screen.sidebar.collapsed_at(200));
    }

    #[test]
    fn ctrl_w_maps_to_sidebar_toggle() {
        let screen = SessionScreen::new();
        let key =
            termina::event::KeyEvent::new(KeyCode::Char('w'), termina::event::Modifiers::CONTROL);
        assert!(matches!(
            screen.map_event(&key),
            Some(SessionMessage::Sidebar(SidebarMessage::Toggle))
        ));
    }

    #[test]
    fn search_submit_parses_with_args() {
        let mut screen = SessionScreen::new();
        screen.input.width.set(40);
        screen.input.buffer.set("/search foo bar");
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::RunCommand {
                action: CommandRef::Builtin(CommandAction::Search),
                args: Some(args)
            }) if args == "foo bar"
        ));
        screen.input.buffer.set("/search");
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::RunCommand {
                action: CommandRef::Builtin(CommandAction::Search),
                args: None
            })
        ));
    }

    #[test]
    fn escape_exits_search_and_clears_the_highlight() {
        let mut screen = SessionScreen::new();
        screen.open_search(Some("hi"));
        assert!(screen.search.is_open());
        assert_eq!(screen.chat.search_needle().as_deref(), Some("hi"));

        let msg = screen.map_event(&KeyEvent::from(KeyCode::Escape));
        assert!(matches!(
            msg,
            Some(SessionMessage::Search(SearchMessage::Exit))
        ));
        screen.update(msg.expect("mapped escape"));
        assert!(!screen.search.is_open());
        assert!(screen.chat.search_needle().is_none());
    }

    #[test]
    fn session_change_resets_search_text() {
        let mut screen = SessionScreen::new();
        screen.open_search(Some("stale"));
        screen.update(SessionMessage::Reset);
        assert!(!screen.search.is_open());
        assert!(screen.chat.search_needle().is_none());

        screen.open_search(Some("stale"));
        screen.update(SessionMessage::Forked {
            session: shuvarie_core::Session::new(),
            prompt: None,
        });
        assert!(!screen.search.is_open());
        assert!(screen.chat.search_needle().is_none());
    }

    #[test]
    fn search_edits_flow_into_the_chat_needle() {
        let mut screen = SessionScreen::new();
        screen.open_search(Some("ab"));
        screen.update(SessionMessage::Search(SearchMessage::Insert('c')));
        assert_eq!(screen.chat.search_needle().as_deref(), Some("abc"));
        screen.update(SessionMessage::Search(SearchMessage::Backspace));
        assert_eq!(screen.chat.search_needle().as_deref(), Some("ab"));
    }

    #[test]
    fn search_mode_routes_keys_away_from_the_input() {
        let mut screen = SessionScreen::new();
        screen.open_search(Some("a"));

        assert!(matches!(
            screen.map_event(&KeyEvent::from(KeyCode::Char('x'))),
            Some(SessionMessage::Search(SearchMessage::Insert('x')))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::from(KeyCode::Tab)),
            Some(SessionMessage::Search(SearchMessage::Swallow))
        ));
        assert!(matches!(
            screen.map_event(&KeyEvent::from(KeyCode::Left)),
            Some(SessionMessage::Search(SearchMessage::CursorLeft))
        ));
        assert!(
            matches!(
                screen.map_event(&KeyEvent::from(KeyCode::Up)),
                Some(SessionMessage::Chat(ChatMessage::ScrollUp))
            ),
            "scroll keys still reach the chat"
        );
        assert!(matches!(
            screen.map_event(&KeyEvent::from(KeyCode::Down)),
            Some(SessionMessage::Chat(ChatMessage::ScrollDown))
        ));
        assert_eq!(screen.input.buffer.value, "", "no leak into the prompt");
    }

    #[test]
    fn search_mode_captures_paste() {
        let mut screen = SessionScreen::new();
        screen.open_search(Some("a"));
        assert!(matches!(
            screen.map_paste("xyz"),
            Some(SessionMessage::Search(SearchMessage::Paste(p))) if p == "xyz"
        ));
    }

    #[test]
    fn search_tooltip_paints_over_the_history_top_right() {
        let mut screen = SessionScreen::new();
        screen.open_search(Some("zz"));
        let buf = draw(&screen, 100, 30);
        // The tooltip floats over the history pane's top-right corner: the
        // needle row and the exit hint, with the "search" title above it.
        let title = content_row_text(&buf, 1);
        assert!(title.contains("search"), "title row: {title:?}");
        let text_row = content_row_text(&buf, 3);
        assert!(text_row.contains("zz"), "needle row: {text_row:?}");
        assert!(
            text_row.contains("no matches"),
            "match label on an empty chat: {text_row:?}"
        );
        assert!(
            title.trim_end().ends_with("search"),
            "pinned to the right edge: {title:?}"
        );
    }

    /// The drawer: Enter on a focused subagent opens it, Esc closes it, the
    /// keys scroll it (and are swallowed so the hidden composer takes nothing),
    /// and while open it covers the right of the content column with the chat
    /// behind it dimmed.
    #[test]
    fn subagent_drawer_opens_swallows_keys_and_closes_on_escape() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Chat(ChatMessage::SubagentStarted {
            instruction: "map the parser".into(),
            call_id: Some("call-1".into()),
            waiting: false,
        }));
        screen.update(SessionMessage::Chat(ChatMessage::SubagentText {
            parent: "call-1".into(),
            text: "found the parser".into(),
        }));
        screen.update(SessionMessage::Chat(ChatMessage::SubagentFinished {
            ok: true,
            duration_ms: 900,
            call_id: Some("call-1".into()),
        }));
        assert!(!screen.chat.is_drawer_open());

        // Focus into the chat (the subagent is the only block) and press Enter.
        screen.update(SessionMessage::Focus(FocusMessage::Chat));
        assert_eq!(
            screen.focus,
            Focus::Chat(BlockAddr { turn: 0, block: 0 }),
            "focus lands on the subagent block"
        );
        let msg = screen
            .map_event(&KeyCode::Enter.into())
            .expect("Enter maps");
        screen.update(msg);
        assert!(screen.chat.is_drawer_open(), "Enter opens the drawer");

        let buf = draw(&screen, 100, 30);
        let (drawer_row, drawer_text) = find_row(&buf, "subagent · done");
        assert!(
            drawer_text.contains("subagent · done"),
            "drawer title visible: {drawer_text:?}"
        );
        let (inner_row, inner_text) = find_row(&buf, "found the parser");
        assert!(
            inner_text.contains("found the parser"),
            "the inner chat renders in the drawer: {inner_text:?}"
        );
        assert!(inner_row > drawer_row, "body below the title");

        // The chat behind the drawer (left strip) is dimmed.
        let dimmed = (0..buf.area().width).any(|x| {
            (0..buf.area().height)
                .any(|y| buf[(x, y)].modifier.contains(ratatui::style::Modifier::DIM))
        });
        assert!(dimmed, "the main chat behind the drawer is dimmed");

        // Keys are swallowed: typing goes nowhere and does not reach the input.
        let typed = screen
            .map_event(&KeyCode::Char('x').into())
            .expect("swallowed");
        assert!(matches!(
            typed,
            SessionMessage::Chat(ChatMessage::Drawer(DrawerMove::Swallow))
        ));
        screen.update(typed);
        assert!(
            screen.input.buffer.value.is_empty(),
            "the composer is hidden"
        );

        // Scrolling keys drive the drawer, not the chat.
        let msg = screen.map_event(&KeyCode::Down.into()).expect("maps");
        assert!(matches!(
            msg,
            SessionMessage::Chat(ChatMessage::Drawer(DrawerMove::Down))
        ));

        // Esc closes it.
        let msg = screen.map_event(&KeyCode::Escape.into()).expect("maps");
        assert!(matches!(
            msg,
            SessionMessage::Chat(ChatMessage::Drawer(DrawerMove::Close))
        ));
        screen.update(msg);
        assert!(!screen.chat.is_drawer_open(), "Esc closes the drawer");
        let buf = draw(&screen, 100, 30);
        let still_drawn =
            (0..buf.area().height).any(|y| row_text(&buf, y).contains("found the parser"));
        assert!(!still_drawn, "the inner chat is gone with the drawer");
    }

    /// Ctrl+O targets a focused subagent's drawer; with no focus it opens the
    /// newest subagent's drawer instead of flipping a tool block.
    #[test]
    fn ctrl_o_opens_the_subagent_drawer() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Chat(ChatMessage::SubagentStarted {
            instruction: "map the parser".into(),
            call_id: Some("call-1".into()),
            waiting: false,
        }));
        let ctrl_o =
            termina::event::KeyEvent::new(KeyCode::Char('o'), termina::event::Modifiers::CONTROL);
        let msg = screen.map_event(&ctrl_o).expect("Ctrl+O maps");
        assert!(matches!(
            msg,
            SessionMessage::Chat(ChatMessage::ToggleLastTool)
        ));
        screen.update(msg);
        assert!(
            screen.chat.is_drawer_open(),
            "Ctrl+O opens the newest subagent's drawer"
        );
        // Ctrl+O again closes it (the drawer owns the chord while open).
        let msg = screen.map_event(&ctrl_o).expect("Ctrl+O maps");
        assert!(matches!(
            msg,
            SessionMessage::Chat(ChatMessage::Drawer(DrawerMove::Close))
        ));
        screen.update(msg);
        assert!(!screen.chat.is_drawer_open());
    }

    #[test]
    fn btw_submit_dispatches_the_side_question_and_keeps_pending_chips() {
        let mut screen = SessionScreen::new();
        screen.attach_picked("docs/plan.pdf".into());
        screen.take_deferred_effects();
        screen.input.buffer.set("/btw why is this slow?");
        let effect = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        assert!(
            matches!(
                effect,
                Some(SessionEffect::RunCommand {
                    action: CommandRef::Builtin(CommandAction::Btw),
                    args: Some(ref question),
                }) if question == "why is this slow?"
            ),
            "{effect:?}"
        );
        assert_eq!(
            screen.pending_paths(),
            vec!["docs/plan.pdf".to_string()],
            "a side question leaves the composer's attachments for the main send"
        );
    }

    /// A `/btw` side question's own tab renders the fork's answer and status,
    /// and Escape on the finished answer asks the app to close that tab.
    #[test]
    fn side_question_tab_renders_the_fork_answer_and_closes_on_escape() {
        let mut screen =
            SessionScreen::new_side_question("side question?".into(), "btw: side".into());
        assert!(screen.is_side_question_tab());
        assert!(screen.side.is_open());
        assert!(screen.side.is_running());
        screen.update(SessionMessage::SideQuestion(SideQuestionEvent::Token {
            content: "side answer".into(),
        }));

        let buf = draw(&screen, 100, 24);
        let (_, header) = find_row(&buf, "Side question");
        assert!(header.contains("running"), "header: {header:?}");
        assert!(header.contains("not saved"), "header: {header:?}");
        find_row(&buf, "side question?");
        let (_, answer) = find_row(&buf, "side answer");
        assert!(answer.contains("side answer"), "body: {answer:?}");

        screen.update(SessionMessage::SideQuestion(SideQuestionEvent::Done));
        assert!(!screen.side.is_running());
        assert!(screen.side.is_open(), "the finished answer stays up");
        let buf = draw(&screen, 100, 24);
        let (_, header) = find_row(&buf, "Side question");
        assert!(header.contains("done"), "header: {header:?}");
        find_row(&buf, "Esc close");

        let msg = key(&screen, KeyCode::Escape).expect("Escape maps");
        assert!(matches!(msg, SessionMessage::Side(_)));
        let effect = screen.update(msg);
        assert!(matches!(effect, Some(SessionEffect::CloseSideQuestionTab)));
        assert!(!screen.side.is_open());
    }

    #[test]
    fn side_question_tab_escape_also_closes_a_running_fork() {
        let mut screen = SessionScreen::new_side_question("side?".into(), "btw: side".into());
        let msg = key(&screen, KeyCode::Escape).expect("Escape maps");
        assert!(matches!(msg, SessionMessage::Side(_)));
        let effect = screen.update(msg);
        assert!(matches!(effect, Some(SessionEffect::CloseSideQuestionTab)));
        assert!(!screen.side.is_open());
    }

    #[test]
    fn side_question_tab_swallows_keys_and_paste() {
        let mut screen = SessionScreen::new_side_question("why?".into(), "btw: why".into());
        assert!(matches!(
            key(&screen, KeyCode::Char('x')),
            Some(SessionMessage::Side(
                side_question::SideQuestionMessage::Swallow
            ))
        ));
        assert!(
            screen.map_paste("typed").is_none(),
            "paste cannot leak into the hidden composer"
        );
        assert_eq!(
            screen
                .side
                .update_key(side_question::SideQuestionMessage::Dismiss),
            Some(side_question::SideQuestionEffect::Cancel)
        );
    }

    #[test]
    fn a_closed_side_question_screen_ignores_late_events() {
        let mut screen = SessionScreen::new_side_question("why?".into(), "btw: why".into());
        let msg = key(&screen, KeyCode::Escape).expect("Escape maps");
        screen.update(msg);
        assert!(!screen.side.is_open());
        // A straggler from the cancelled fork cannot repopulate the closed tab.
        screen.update(SessionMessage::SideQuestion(SideQuestionEvent::Token {
            content: "late".into(),
        }));
        assert!(!screen.side.is_open());
        let buf = draw(&screen, 100, 24);
        assert!(
            !(0..buf.area().height).any(|y| row_text(&buf, y).contains("late")),
            "the closed tab paints no straggler text"
        );
    }

    #[test]
    fn side_question_tab_renders_its_error() {
        let mut screen = SessionScreen::new_side_question("why?".into(), "btw: why".into());
        screen.update(SessionMessage::SideQuestion(SideQuestionEvent::Error {
            error: "no active provider".into(),
        }));
        assert!(!screen.side.is_running());
        let buf = draw(&screen, 100, 24);
        let (_, header) = find_row(&buf, "Side question");
        assert!(header.contains("error"), "header: {header:?}");
        let (_, error) = find_row(&buf, "no active provider");
        assert!(error.contains("no active provider"), "footer: {error:?}");
    }

    /// A permission ask in a side-question tab opens that tab's prompt first
    /// (keys go to it, not the panel) and does not arm the main busy row.
    #[test]
    fn side_question_tab_routes_permission_keys_first_and_stays_idle() {
        let mut screen = SessionScreen::new_side_question("why?".into(), "btw: why".into());
        screen.update(SessionMessage::PermissionRequested {
            id: 1,
            description: "Read `secret.txt`".into(),
            allow_session: true,
            allow_dir: true,
        });
        assert_eq!(screen.busy_kind, BusyKind::Idle);
        assert!(screen.status.is_none());
        assert!(screen.permission.open);
        let buf = draw(&screen, 100, 24);
        find_row(&buf, "Permission required");
        let msg = key(&screen, KeyCode::Char('y')).expect("allow key maps");
        assert!(matches!(
            msg,
            SessionMessage::Permission(PermissionMessage::Allow)
        ));
        let effect = screen.update(msg);
        assert!(matches!(
            effect,
            Some(SessionEffect::PermissionDecide { id: 1, .. })
        ));
        assert!(!screen.permission.open);
    }

    /// Two tool calls of one batch can both pause on an `ask` verdict: the
    /// second ask must queue behind the first instead of replacing it, or the
    /// first call's id would never be answered and the call would wedge.
    #[test]
    fn concurrent_permission_asks_are_answered_one_at_a_time() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::PermissionRequested {
            id: 1,
            description: "Run tool `codemode`? first".into(),
            allow_session: true,
            allow_dir: false,
        });
        screen.update(SessionMessage::PermissionRequested {
            id: 2,
            description: "Run tool `codemode`? second".into(),
            allow_session: true,
            allow_dir: false,
        });
        assert!(screen.permission.open);
        assert_eq!(screen.permission.id, 1, "the first ask is shown");
        assert!(
            screen.permission.description.contains("first"),
            "{}",
            screen.permission.description
        );

        let effect = screen.update(SessionMessage::Permission(PermissionMessage::Allow));
        assert!(matches!(
            effect,
            Some(SessionEffect::PermissionDecide {
                id: 1,
                decision: shuvarie_core::PermissionAnswer::Allow,
            })
        ));
        assert!(screen.permission.open, "the queued ask takes the prompt");
        assert_eq!(screen.permission.id, 2);
        assert!(
            screen.permission.description.contains("second"),
            "{}",
            screen.permission.description
        );

        let effect = screen.update(SessionMessage::Permission(PermissionMessage::Deny));
        assert!(matches!(
            effect,
            Some(SessionEffect::PermissionDecide {
                id: 2,
                decision: shuvarie_core::PermissionAnswer::Deny,
            })
        ));
        assert!(!screen.permission.open, "no ask is left");
    }
}

#[cfg(test)]
mod compose_tests {
    use super::tests::{content_row_text, draw};
    use super::*;
    use shuvarie_core::attachments::AttachmentProbe;
    use termina::event::KeyCode;

    fn type_text(screen: &mut SessionScreen, text: &str) {
        for ch in text.chars() {
            screen.update(SessionMessage::Text(TextAreaMessage::Input(ch)));
        }
    }

    fn key(screen: &SessionScreen, code: KeyCode) -> Option<SessionMessage> {
        screen.map_event(&termina::event::KeyEvent::new(
            code,
            termina::event::Modifiers::NONE,
        ))
    }

    #[test]
    fn a_pending_attachment_is_probed_and_renders_a_chip() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Attach {
            path: "plan.pdf".into(),
        });
        // The strip's probe round-trips once for the new path set.
        let deferred = screen.take_deferred_effects();
        let probe_token = match deferred.last() {
            Some(SessionEffect::ProbeAttachments { token, paths }) => {
                assert_eq!(paths, &["plan.pdf".to_string()]);
                *token
            }
            other => panic!("expected the probe last: {other:?}"),
        };
        assert_eq!(screen.pending.len(), 1);
        assert!(screen.pending[0].probe.is_none());
        // The reply fills the strip with chips.
        screen.update(SessionMessage::AttachmentsProbed {
            token: probe_token,
            items: vec![AttachmentProbe {
                kind: Some(shuvarie_llm::AttachmentKind::Document),
                size: Some(4096),
                error: None,
            }],
        });
        assert_eq!(
            screen.pending[0].probe.as_ref().unwrap().kind,
            Some(shuvarie_llm::AttachmentKind::Document)
        );
        // A stale reply (an older token) never clobbers it.
        screen.update(SessionMessage::AttachmentsProbed {
            token: 0,
            items: vec![AttachmentProbe {
                kind: None,
                size: None,
                error: Some("missing file".into()),
            }],
        });
        assert!(screen.pending[0].probe.as_ref().unwrap().error.is_none());
        // The chip line renders above the input (its own row).
        let buf = draw(&screen, 100, 30);
        let chip_rows = (0..buf.area().height)
            .filter(|y| content_row_text(&buf, *y).contains("plan.pdf"))
            .count();
        assert!(chip_rows > 0, "the chip renders somewhere");
        // The composer text carries no attachments any more: an `@path` typed
        // into the buffer is prose, and the pending set is untouched by it.
        screen.take_deferred_effects();
        type_text(&mut screen, "look at @plan.pdf");
        assert_eq!(
            screen.pending.len(),
            1,
            "an `@path` in the buffer attaches nothing"
        );
        assert!(
            screen.take_deferred_effects().is_empty(),
            "nothing new to probe"
        );
    }

    #[test]
    fn a_pasted_file_path_becomes_a_dropped_attachment_and_is_probed() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("Screenshot 2026-05-27 at 13.37.31.png");
        std::fs::write(&shot, b"\x89PNG\r\n\x1a\n").unwrap();
        let shot = shot.to_string_lossy().to_string();
        let mut screen = SessionScreen::new();
        // A bracketed paste that decodes to a dropped screenshot path (the
        // backslash escapes are what most terminals wrap the spaces in).
        let payload = shot.replace(' ', "\\ ");
        let Some(SessionMessage::PastedPath { text, path }) = screen.map_paste(&payload) else {
            panic!("the drop decodes to a path");
        };
        assert_eq!(path, shot);
        assert_eq!(
            text, payload,
            "the raw payload rides along for the fallback"
        );
        screen.update(SessionMessage::PastedPath { text, path });
        assert_eq!(screen.pending.len(), 1);
        assert_eq!(screen.pending[0].origin, PendingOrigin::Dropped);
        // The chip is the file name, not the whole temp path.
        assert_eq!(
            screen.pending[0].label(),
            "Screenshot 2026-05-27 at 13.37.31.png"
        );
        // The structural attach still queues a probe for the strip.
        let deferred = screen.take_deferred_effects();
        assert!(matches!(
            deferred.last(),
            Some(SessionEffect::ProbeAttachments { paths, .. }) if paths == &[shot]
        ));
        // The buffer text is untouched: a drop is not text.
        assert!(screen.input.buffer.value.is_empty());
        // A second drop of the same file is a no-op.
        let again = dir
            .path()
            .join("Screenshot 2026-05-27 at 13.37.31.png")
            .to_string_lossy()
            .to_string();
        screen.update(SessionMessage::PastedPath {
            text: again.clone(),
            path: again,
        });
        assert_eq!(screen.pending.len(), 1, "deduped by path");
        assert!(screen.input.buffer.value.is_empty(), "still not text");
    }

    #[test]
    fn a_pasted_path_that_is_not_a_file_pastes_as_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("shots")).unwrap();
        let payloads = [
            // Path-shaped, but a directory: a path, not a file.
            dir.path().join("shots").to_string_lossy().to_string(),
            // Path-shaped, but nothing is there.
            dir.path().join("gone.png").to_string_lossy().to_string(),
        ];
        for payload in payloads {
            let mut screen = SessionScreen::new();
            let Some(SessionMessage::PastedPath { text, path }) = screen.map_paste(&payload) else {
                panic!("{payload} is path-shaped");
            };
            screen.update(SessionMessage::PastedPath { text, path });
            assert!(screen.pending.is_empty(), "no chip for {payload}");
            assert!(
                screen.take_deferred_effects().is_empty(),
                "nothing to probe for {payload}"
            );
            assert_eq!(screen.input.buffer.value, payload, "the payload was text");
        }
    }

    #[test]
    fn prose_paste_stays_text() {
        let screen = SessionScreen::new();
        assert!(matches!(
            screen.map_paste("just some prose"),
            Some(SessionMessage::Text(TextAreaMessage::Paste(text))) if text == "just some prose"
        ));
    }

    #[test]
    fn a_slash_argument_paste_is_never_a_dropped_file() {
        let mut screen = SessionScreen::new();
        // `/new` stays available without a session (unlike `/export`).
        type_text(&mut screen, "/new");
        assert!(screen.slash.active(), "the menu is open on `/new`");
        assert!(matches!(
            screen.map_paste("/tmp/out.json"),
            Some(SessionMessage::Text(TextAreaMessage::Paste(text))) if text == "/tmp/out.json"
        ));
    }

    #[test]
    fn clipboard_attach_holds_a_preprobed_dropped_attachment() {
        let mut screen = SessionScreen::new();
        // Ctrl+Shift+V / Alt+Shift+V ask for a clipboard read.
        let ctrl_shift_v = termina::event::KeyEvent::new(
            KeyCode::Char('v'),
            termina::event::Modifiers::CONTROL | termina::event::Modifiers::SHIFT,
        );
        assert!(matches!(
            screen.map_event(&ctrl_shift_v),
            Some(SessionMessage::AttachClipboard)
        ));
        let alt_shift_v = termina::event::KeyEvent::new(
            KeyCode::Char('v'),
            termina::event::Modifiers::ALT | termina::event::Modifiers::SHIFT,
        );
        assert!(matches!(
            screen.map_event(&alt_shift_v),
            Some(SessionMessage::AttachClipboard)
        ));
        // Plain Ctrl+V stays the half-page scroll.
        assert!(matches!(
            screen.map_event(&termina::event::KeyEvent::new(
                KeyCode::Char('v'),
                termina::event::Modifiers::CONTROL
            )),
            Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
        ));
        // The core's staged image arrives as a pre-probed dropped attachment.
        screen.update(SessionMessage::ClipboardAttached {
            path: "/tmp/shuvarie-paste-1-2/clipboard.png".into(),
            probe: AttachmentProbe {
                kind: Some(shuvarie_llm::AttachmentKind::Image),
                size: Some(2048),
                error: None,
            },
        });
        assert_eq!(screen.pending.len(), 1);
        assert_eq!(screen.pending[0].origin, PendingOrigin::Dropped);
        assert_eq!(
            screen.pending[0].probe.as_ref().unwrap().kind,
            Some(shuvarie_llm::AttachmentKind::Image)
        );
        // The chip shows the file name, not the whole temp path.
        assert_eq!(screen.pending[0].label(), "clipboard.png");
    }

    #[test]
    fn send_carries_every_pending_attachment() {
        let mut screen = SessionScreen::new();
        type_text(&mut screen, "hi");
        screen.push_pending("docs/plan.pdf".into(), PendingOrigin::Picked, None);
        screen.update(SessionMessage::Attach {
            path: "/tmp/dropped shot.png".into(),
        });
        let effect = screen
            .update(SessionMessage::Text(TextAreaMessage::Submit))
            .expect("a send");
        match effect {
            SessionEffect::SendMessage {
                content,
                attachments,
                ..
            } => {
                assert_eq!(content, "hi", "the prompt text carries no paths");
                assert_eq!(
                    attachments,
                    vec![
                        "docs/plan.pdf".to_string(),
                        "/tmp/dropped shot.png".to_string()
                    ]
                );
            }
            other => panic!("expected a send: {other:?}"),
        }
        assert!(screen.pending.is_empty(), "a submit clears the pending set");
    }

    #[test]
    fn the_attach_command_opens_the_finder_and_keeps_the_pending_chips() {
        let mut screen = SessionScreen::new();
        screen.update(SessionMessage::Attach {
            path: "plan.pdf".into(),
        });
        screen.take_deferred_effects();
        type_text(&mut screen, "/attach docs");
        // The command asks the app to open the picker over `docs`; the buffer
        // is consumed and the pending chip survives (the picker adds to the
        // strip, it never replaces it).
        let effect = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        assert!(
            matches!(
                &effect,
                Some(SessionEffect::OpenAttachFinder { dir: Some(dir) }) if dir == "docs"
            ),
            "{effect:?}"
        );
        assert!(screen.input.buffer.value.is_empty());
        assert_eq!(screen.pending.len(), 1, "the chip is still attached");
        assert!(
            screen.take_deferred_effects().is_empty(),
            "no probe is re-issued for an unchanged set"
        );
    }

    #[test]
    fn a_finder_pick_becomes_a_probed_pending_attachment() {
        let mut screen = SessionScreen::new();
        // The app's picker hands its choice to the composer.
        screen.attach_picked("docs/plan.pdf".into());
        assert_eq!(screen.pending.len(), 1);
        assert_eq!(screen.pending[0].path, "docs/plan.pdf");
        assert_eq!(screen.pending[0].origin, PendingOrigin::Picked);
        // The pick is probed for the strip, whose chip shows the picked path.
        let deferred = screen.take_deferred_effects();
        assert!(matches!(
            deferred.as_slice(),
            [SessionEffect::ProbeAttachments { paths, .. }]
                if paths == &["docs/plan.pdf".to_string()]
        ));
        assert_eq!(screen.pending[0].label(), "docs/plan.pdf");
        // A repeat pick of the same file is a no-op (no duplicate chip).
        screen.attach_picked("docs/plan.pdf".into());
        assert_eq!(screen.pending.len(), 1);
        assert!(screen.take_deferred_effects().is_empty());
    }

    #[test]
    fn the_manage_command_opens_the_dialog_and_keeps_the_pending_chips() {
        let mut screen = SessionScreen::new();
        screen.attach_picked("docs/plan.pdf".into());
        screen.take_deferred_effects();
        type_text(&mut screen, "/manage-attachments");
        // The dialog edits the strip rather than sending a turn, so the submit
        // must hand the chips back and dispatch the builtin like a menu launch.
        let effect = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
        assert!(
            matches!(
                effect,
                Some(SessionEffect::RunCommand {
                    action: CommandRef::Builtin(CommandAction::ManageAttachments),
                    args: None
                })
            ),
            "{effect:?}"
        );
        assert_eq!(screen.pending.len(), 1, "the chip is still attached");
        assert!(
            screen.take_deferred_effects().is_empty(),
            "no probe is re-issued for an unchanged set"
        );
        // A launch from the inline menu follows the same rule.
        type_text(&mut screen, "/manage-attachments");
        assert!(screen.slash.active(), "the menu is open on the alias");
        let launch = screen.update(SessionMessage::Slash(SlashMessage::Run));
        assert!(
            matches!(
                launch,
                Some(SessionEffect::RunCommand {
                    action: CommandRef::Builtin(CommandAction::ManageAttachments),
                    args: None
                })
            ),
            "{launch:?}"
        );
        assert_eq!(screen.pending.len(), 1, "the menu launch keeps the chip");
    }

    #[test]
    fn the_strip_can_be_reordered_and_trimmed_in_place() {
        let mut screen = SessionScreen::new();
        for path in ["a.md", "b.md", "c.md"] {
            screen.attach_picked(path.into());
        }
        screen.take_deferred_effects();
        // A reorder is a send-order change: the new order is what the prompt
        // will carry, and the set is re-probed under a fresh token so a reply
        // to the old order can never land on the wrong chip.
        assert!(screen.move_attachment(2, 0));
        assert_eq!(
            screen.pending_paths(),
            vec!["c.md".to_string(), "a.md".to_string(), "b.md".to_string()]
        );
        assert!(matches!(
            screen.take_deferred_effects().as_slice(),
            [SessionEffect::ProbeAttachments { paths, .. }]
                if paths == &["c.md".to_string(), "a.md".to_string(), "b.md".to_string()]
        ));
        // Removing a row re-probes the rest, and out-of-range edits are no-ops.
        assert!(screen.remove_attachment(1));
        assert_eq!(
            screen.pending_paths(),
            vec!["c.md".to_string(), "b.md".to_string()]
        );
        assert!(matches!(
            screen.take_deferred_effects().as_slice(),
            [SessionEffect::ProbeAttachments { paths, .. }]
                if paths == &["c.md".to_string(), "b.md".to_string()]
        ));
        assert!(!screen.remove_attachment(2));
        assert!(!screen.move_attachment(1, 1));
        assert!(!screen.move_attachment(0, 5));
        assert_eq!(
            screen.pending_paths(),
            vec!["c.md".to_string(), "b.md".to_string()]
        );
        // The last two removals re-probe the surviving path once, then leave an
        // empty strip that asks the core for nothing at all.
        assert!(screen.remove_attachment(0));
        assert!(matches!(
            screen.take_deferred_effects().as_slice(),
            [SessionEffect::ProbeAttachments { paths, .. }] if paths == &["b.md".to_string()]
        ));
        assert!(screen.remove_attachment(0));
        assert!(screen.pending_attachments().is_empty());
        assert!(screen.take_deferred_effects().is_empty());
    }

    #[test]
    fn viewer_opens_through_the_images_slash_command() {
        let mut screen = SessionScreen::new();
        screen.input.width.set(40);
        // Tab with an empty composer no longer opens the viewer: the command
        // owns that entry point, and Tab now shifts focus into the chat.
        assert!(matches!(
            key(&screen, KeyCode::Tab),
            Some(SessionMessage::Focus(FocusMessage::Chat))
        ));
        // The command routes to the viewer through the builtin action.
        screen.input.buffer.set("/images");
        assert!(matches!(
            screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
            Some(SessionEffect::RunCommand {
                action: CommandRef::Builtin(CommandAction::Images),
                args: None
            })
        ));
        // No images yet: the menu entry is hidden, opening is a no-op with a
        // status notice explaining why.
        assert!(
            screen
                .update(SessionMessage::OpenMediaViewer { sha: None })
                .is_none()
        );
        assert_eq!(
            screen.status.as_deref(),
            Some("No images attached in this session")
        );
        assert!(!screen.slash.available(CommandAction::Images));
        // TurnStarted delivers a turn with an image (the session-side path).
        screen.update(SessionMessage::TurnStarted {
            content: "look".into(),
            attachments: vec![shuvarie_llm::Attachment {
                kind: shuvarie_llm::AttachmentKind::Image,
                name: "shot.png".into(),
                media_type: "image/png".into(),
                size: 2048,
                sha256: "sha_x".into(),
            }],
            steered: false,
        });
        assert!(screen.chat.has_images());
        assert!(screen.slash.available(CommandAction::Images));
        // Opening returns the viewer effect with the gallery and sha.
        match screen.update(SessionMessage::OpenMediaViewer {
            sha: Some("sha_x".into()),
        }) {
            Some(SessionEffect::OpenMediaViewer { items, selected }) => {
                assert_eq!(items, vec![("sha_x".to_string(), "shot.png".to_string())]);
                assert_eq!(selected.as_deref(), Some("sha_x"));
            }
            other => panic!("expected the open effect: {other:?}"),
        }
    }
}
