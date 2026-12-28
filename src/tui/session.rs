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

/// A one-line, width-bounded preview of a subagent title for the status row.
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
    /// Replaces the conversation's goals (`/goal`) as the core last reported
    /// them: the active one shows above the composer and the sidebar lists
    /// every goal with its status.
    SetGoals {
        goals: Vec<shuvarie_core::Goal>,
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
    /// Enter chat search mode (`/` while the chat holds focus).
    OpenSearch,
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
    /// The conversation's goals (`/goal`), oldest first, as the core last
    /// reported them; at most one is active.
    goals: Vec<shuvarie_core::Goal>,
    skills: Vec<Skill>,
    custom_commands: Vec<shuvarie_core::CustomCommand>,
    /// Last painted layout rects, for mouse zone routing between frames.
    input_area: Cell<Rect>,
    history_area: Cell<Rect>,
    /// The dimmed strip of the chat left visible beside an open subagent
    /// drawer (empty while it is closed), for click routing between frames.
    drawer_behind: Cell<Rect>,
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
}

/// The session page's geometry for one frame, computed by
/// [`SessionScreen::page_layout`] and read by both the layout pass and the
/// paint pass.
struct PageLayout {
    /// The sidebar column, or `None` when it is collapsed into the content.
    sidebar_area: Option<Rect>,
    content_area: Rect,
    title_area: Rect,
    todos_area: Rect,
    history_area: Rect,
    /// The history pane inside its horizontal padding: the chat's (or the side
    /// panel's) area.
    history_inner: Rect,
    strip_area: Rect,
    /// The Active Goal indicator row directly above the composer (1 row while
    /// a goal is active, 0 otherwise).
    goal_area: Rect,
    input_area: Rect,
    status_area: Rect,
    info_area: Rect,
    footer_area: Rect,
    working_rows: u16,
    goal_rows: u16,
    strip_rows: u16,
    collapsed: bool,
}

/// The subagent drawer's rect inside the content column, plus the strip of the
/// chat left visible on its left (dimmed behind it).
fn drawer_rects(content_area: Rect) -> (Rect, Rect) {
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
    (drawer, behind)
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
            goals: Vec::new(),
            skills: Vec::new(),
            custom_commands: Vec::new(),
            input_area: Cell::new(Rect::default()),
            history_area: Cell::new(Rect::default()),
            drawer_behind: Cell::new(Rect::default()),
            copy_on_select: false,
            keys: KeyMap::default(),
            focus: Focus::Input,
            models_used: Vec::new(),
            pending_token: 0,
            requested_probes: Vec::new(),
            pending: Vec::new(),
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
            .map_err(|e| format!("failed to expand command {}: {e}", invocation.name))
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

    /// Expand and send a custom command by name; `args` bind the template's
    /// `arguments` variable (or trail the template).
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
                self.error = Some(format!("failed to expand command {name}: {error}"));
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
    pub fn attach_picked(&mut self, path: String) -> Vec<SessionEffect> {
        self.push_pending(path, PendingOrigin::Picked, None);
        self.sync_compose().into_iter().collect()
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
    pub fn remove_attachment(&mut self, index: usize) -> Vec<SessionEffect> {
        if index >= self.pending.len() {
            return Vec::new();
        }
        self.pending.remove(index);
        self.sync_compose().into_iter().collect()
    }

    /// Move the pending attachment at `from` to position `to`, shifting the rows
    /// between (`/manage-attachments`'s reorder). The strip's order is the send
    /// order, so the move is the whole point. The token bump
    /// [`SessionScreen::sync_compose`] makes for the new order drops replies to
    /// the probe of the old one.
    pub fn move_attachment(&mut self, from: usize, to: usize) -> Vec<SessionEffect> {
        if from >= self.pending.len() || to >= self.pending.len() || from == to {
            return Vec::new();
        }
        let attachment = self.pending.remove(from);
        self.pending.insert(to, attachment);
        self.sync_compose().into_iter().collect()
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
                let keys = &self.keys;
                if keys.matches(KeyAction::ScrollPageUp, key) {
                    DrawerMove::PageUp
                } else if keys.matches(KeyAction::ScrollPageDown, key) {
                    DrawerMove::PageDown
                } else if keys.matches(KeyAction::ScrollHalfUp, key) {
                    DrawerMove::HalfUp
                } else if keys.matches(KeyAction::ScrollHalfDown, key) {
                    DrawerMove::HalfDown
                } else {
                    match key.code {
                        KeyCode::Escape => DrawerMove::Close,
                        KeyCode::Up => DrawerMove::Up,
                        KeyCode::Down => DrawerMove::Down,
                        KeyCode::PageUp => DrawerMove::PageUp,
                        KeyCode::PageDown => DrawerMove::PageDown,
                        KeyCode::Char('k') => DrawerMove::Up,
                        KeyCode::Char('j') => DrawerMove::Down,
                        KeyCode::Char('g') => DrawerMove::Top,
                        KeyCode::Char('G') => DrawerMove::Bottom,
                        _ => DrawerMove::Swallow,
                    }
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
            let scroll = if self.keys.matches(KeyAction::ScrollDown, key)
                || matches!(key.code, KeyCode::Down)
            {
                Some(ChatMessage::ScrollDown)
            } else if self.keys.matches(KeyAction::ScrollUp, key) || matches!(key.code, KeyCode::Up)
            {
                Some(ChatMessage::ScrollUp)
            } else if self.keys.matches(KeyAction::ScrollHalfDown, key) {
                Some(ChatMessage::ScrollHalfPageDown)
            } else if self.keys.matches(KeyAction::ScrollHalfUp, key) {
                Some(ChatMessage::ScrollHalfPageUp)
            } else {
                None
            };
            return Some(match scroll {
                Some(msg) => SessionMessage::Chat(msg),
                None => SessionMessage::Search(SearchMessage::Swallow),
            });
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
        // Chat scroll chords, from the key map's `scroll-*` actions.
        if let Some(msg) = self.scroll_key(key, chat_focused) {
            return Some(msg);
        }
        if ctrl(key) || alt(key) {
            return if chat_focused {
                None
            } else {
                self.input.map_event(key).map(SessionMessage::Text)
            };
        }
        if chat_focused {
            if key.kind != KeyEventKind::Press {
                return None;
            }
            return match key.code {
                KeyCode::Up => Some(SessionMessage::Focus(FocusMessage::PrevBlock)),
                KeyCode::Down => Some(SessionMessage::Focus(FocusMessage::NextBlock)),
                // `/` enters chat search, mirroring the composer's `/search`.
                KeyCode::Char('/') => Some(SessionMessage::OpenSearch),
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

    /// The chat scroll a key press asks for, from the key map's `scroll-*`
    /// actions. `Ctrl+P`/`Ctrl+N` recall the composer's prompt history first
    /// while it holds entries; the half/full page chords are the chat's own,
    /// and a chord the composer binds (`Ctrl+D` delete, `Ctrl+U`
    /// kill-to-line-start, `Ctrl+B`/`Ctrl+F` cursor moves) stays a text edit
    /// while it holds focus.
    fn scroll_key(&self, key: &KeyEvent, chat_focused: bool) -> Option<SessionMessage> {
        let keys = &self.keys;
        if keys.matches(KeyAction::ScrollDown, key) {
            return Some(if !chat_focused && self.input.wants_recall_down() {
                SessionMessage::Text(TextAreaMessage::CursorDown)
            } else {
                SessionMessage::Chat(ChatMessage::ScrollDown)
            });
        }
        if keys.matches(KeyAction::ScrollUp, key) {
            return Some(if !chat_focused && self.input.wants_recall_up() {
                SessionMessage::Text(TextAreaMessage::CursorUp)
            } else {
                SessionMessage::Chat(ChatMessage::ScrollUp)
            });
        }
        if !chat_focused && self.input.map_event(key).is_some() {
            // The composer owns this chord as an edit.
            return None;
        }
        let msg = if keys.matches(KeyAction::ScrollHalfDown, key) {
            ChatMessage::ScrollHalfPageDown
        } else if keys.matches(KeyAction::ScrollHalfUp, key) {
            ChatMessage::ScrollHalfPageUp
        } else if keys.matches(KeyAction::ScrollPageDown, key) {
            ChatMessage::ScrollPageDown
        } else if keys.matches(KeyAction::ScrollPageUp, key) {
            ChatMessage::ScrollPageUp
        } else {
            return None;
        };
        Some(SessionMessage::Chat(msg))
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

    pub fn update(&mut self, msg: SessionMessage) -> Vec<SessionEffect> {
        self.sync_slash();
        let mut effects: Vec<SessionEffect> = self.update_effect(msg).into_iter().collect();
        // The compose-side sync answers with a re-probe when the pending path
        // set changed under the message (a drop, a paste).
        effects.extend(self.sync_compose());
        self.sync_input_style();
        effects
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
                CommandAction::ManageAttachments | CommandAction::Btw | CommandAction::Goal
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
        // A custom command: render its Minijinja template (with `arguments`
        // bound / trailing args) and send it, carrying the command's `model`
        // override for this turn. An unknown name falls through to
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
                // Guardrail: the submit opened with a trigger char and a
                // command-shaped first word yet matched no command, so it is
                // probably a typo'd invocation rather than prose. Hold it for
                // confirmation instead of sending it. (A path-shaped leading
                // word sends as prose.)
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
                let chat_effects = self.chat.update(msg);
                if reset_focus
                    || matches!(self.focus, Focus::Chat(addr) if !self.chat.has_block(addr))
                {
                    self.focus = Focus::Input;
                }
                self.apply_chat_effects(chat_effects)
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
            SessionMessage::OpenSearch => {
                self.open_search(None);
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
            SessionMessage::SetGoals { goals } => {
                self.goals = goals.clone();
                self.sidebar.update(SidebarMessage::SetGoals { goals });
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
                let chat_effects = self.chat.update(ChatMessage::Forked { session });
                self.apply_chat_effects(chat_effects)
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
                self.goals.clear();
                self.sidebar
                    .update(SidebarMessage::SetGoals { goals: Vec::new() });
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
                let chat_effects = self.chat.update(ChatMessage::Load { session });
                self.apply_chat_effects(chat_effects)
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
                let chat_effects = self.chat.update(ChatMessage::Forked { session });
                if let Some(prompt) = prompt {
                    self.input.stash_draft();
                    self.input.buffer.set(&prompt);
                    self.sync_slash();
                }
                self.apply_chat_effects(chat_effects)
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
                let chat_effects = self.chat.update(turn_message);
                let media = self.apply_chat_effects(chat_effects);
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
                title,
                instruction,
                waiting,
                ..
            } => {
                self.busy_kind = BusyKind::Tool;
                if !waiting {
                    let label = if title.trim().is_empty() {
                        instruction.as_str()
                    } else {
                        title.as_str()
                    };
                    self.status = Some(format!("Spawning subagent: {}", preview(label)));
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

    /// The conversation's active goal (`/goal`), when goal mode is in force.
    pub fn active_goal(&self) -> Option<&shuvarie_core::Goal> {
        self.goals.iter().rev().find(|goal| goal.status.is_active())
    }

    /// The conversation's goals (`/goal`), oldest first, as the core last
    /// reported them: what the bare `/goal` dialog snapshots at open.
    pub fn goals(&self) -> &[shuvarie_core::Goal] {
        &self.goals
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
            // The drawer covers the chat: a press on the dimmed strip beside it
            // dismisses it, and nothing behind it takes the click.
            if matches!(kind, MouseKind::Down)
                && self
                    .drawer_behind
                    .get()
                    .contains(ratatui::layout::Position::new(column, row))
            {
                self.chat.update(ChatMessage::Drawer(DrawerMove::Close));
            }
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
        let chat_effects = self.chat.update(ChatMessage::Mouse { kind, column, row });
        self.apply_chat_effects(chat_effects).into_iter().next()
    }

    /// The pre-frame layout pass: hands the frame's area to the chat (or the
    /// side panel, or the subagent drawer) so it settles its viewport, render
    /// caches and scroll position before [`SessionScreen::view`] paints.
    pub fn layout(&mut self, area: Rect) {
        self.drawer_behind.set(Rect::default());
        if self.mode == ScreenMode::SideQuestion {
            let (body_area, _, _) = self.side_question_areas(area);
            self.side.layout(body_area);
            return;
        }
        let lay = self.page_layout(area);
        self.history_area.set(lay.history_area);
        self.input_area.set(lay.input_area);
        if self.side.is_open() {
            self.side.layout(lay.history_inner);
        } else {
            self.chat.layout(lay.history_inner);
        }
        if self.chat.is_drawer_open() {
            let (drawer, behind) = drawer_rects(lay.content_area);
            self.chat.layout_drawer(drawer);
            self.drawer_behind.set(behind);
        }
    }

    /// The page geometry at `area` from the sidebar, composer and panel state.
    /// Both the layout pass and the paint pass read it, so the chat's viewport
    /// and the panels painted over it can never disagree.
    fn page_layout(&self, area: Rect) -> PageLayout {
        let collapsed = self.sidebar.collapsed_at(area.width);
        let (sidebar_area, content_area) = if collapsed {
            (None, area)
        } else {
            let [sidebar_area, content_area] = Layout::horizontal([Length(30), Min(0)])
                .spacing(1)
                .areas(area);
            (Some(sidebar_area), content_area)
        };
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
        // One row above the composer while a goal is active: the `/goal`
        // indicator naming the goal being pursued.
        let goal_rows = u16::from(self.active_goal().is_some());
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
            goal_area,
            input_area,
            status_area,
            info_area,
            footer_area,
        ] = Layout::vertical([
            Length(1),
            Length(working_rows),
            Min(0),
            Length(strip_rows),
            Length(goal_rows),
            Length(input_height),
            Length(1),
            Length(u16::from(collapsed)),
            Length(1),
        ])
        .areas(content_area);
        let history_inner = Block::new()
            .padding(Padding::horizontal(2))
            .inner(history_area);
        PageLayout {
            sidebar_area,
            content_area,
            title_area,
            todos_area,
            history_area,
            history_inner,
            strip_area,
            goal_area,
            input_area,
            status_area,
            info_area,
            footer_area,
            working_rows,
            goal_rows,
            strip_rows,
            collapsed,
        }
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect) {
        if self.mode == ScreenMode::SideQuestion {
            self.view_side_question(frame, area);
            return;
        }
        let lay = self.page_layout(area);
        if let Some(sidebar_area) = lay.sidebar_area {
            self.sidebar.view(frame, sidebar_area);
        }
        let PageLayout {
            content_area,
            title_area,
            todos_area,
            history_area,
            history_inner,
            strip_area,
            goal_area,
            input_area,
            status_area,
            info_area,
            footer_area,
            working_rows,
            goal_rows,
            strip_rows,
            collapsed,
            ..
        } = lay;

        let title = match &self.session_title {
            Some(t) if !t.is_empty() => t.clone(),
            _ => NEW_SESSION_TITLE.to_string(),
        };
        let bash_mode = self.is_bash_mode();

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

        // The Active Goal indicator sits directly above the composer while
        // goal mode is in force.
        if goal_rows > 0
            && let Some(goal) = self.active_goal()
        {
            let goal_block = Block::new().padding(Padding::horizontal(2));
            let inner = goal_block.inner(goal_area);
            frame.render_widget(Paragraph::new(active_goal_line(goal, inner.width)), inner);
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
            let (drawer, behind) = drawer_rects(content_area);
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
    /// The side-question page's geometry: the padded inner, the body (the
    /// side panel's chat), and the prompt and footer rows under it.
    fn side_question_areas(&self, area: Rect) -> (Rect, Rect, Rect) {
        let inner = Block::new().padding(Padding::horizontal(2)).inner(area);
        let prompt_height = if self.permission.open {
            self.permission.desired_height(inner.width as usize)
        } else if self.passphrase.open {
            self.passphrase.desired_height(inner.width as usize)
        } else {
            0
        };
        let [body_area, prompt_area, footer_area] =
            Layout::vertical([Min(0), Length(prompt_height), Length(1)]).areas(inner);
        (body_area, prompt_area, footer_area)
    }

    fn view_side_question(&self, frame: &mut Frame<'_>, area: Rect) {
        let block = Block::new().padding(Padding::horizontal(2));
        frame.render_widget(block, area);
        let (body_area, prompt_area, footer_area) = self.side_question_areas(area);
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

/// The Active Goal indicator row: the goal id and status, the objective
/// (elided to the row), and how far goal mode has continued it.
fn active_goal_line(goal: &shuvarie_core::Goal, width: u16) -> Line<'static> {
    let prefix = format!("◆ Active Goal #{}", goal.id);
    let suffix = if goal.continuations > 0 {
        format!(" · ×{}", goal.continuations)
    } else {
        String::new()
    };
    let reserved =
        UnicodeWidthStr::width(prefix.as_str()) + UnicodeWidthStr::width(suffix.as_str()) + 3;
    let budget = usize::from(width).saturating_sub(reserved);
    Line::from(vec![
        Span::raw(prefix).fg(theme::accent()).bold(),
        Span::raw(" — ").fg(theme::text_muted()),
        elided_span(&goal.objective, budget, theme::text()),
        Span::raw(suffix).fg(theme::text_dim()),
    ])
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
    /// Applies the effects a chat update returned: shifts keyboard focus to a
    /// clicked block, opens the media viewer at a clicked image, copies a
    /// finalized selection (when `copy-on-select` is on), and turns media
    /// requests into a load effect.
    fn apply_chat_effects(&mut self, effects: Vec<chat::ChatEffect>) -> Option<SessionEffect> {
        let mut out = None;
        for effect in effects {
            match effect {
                chat::ChatEffect::Focus(addr) => self.focus = Focus::Chat(addr),
                chat::ChatEffect::CopySelection => {
                    if self.copy_on_select
                        && let Some(text) = self.chat.selected_text()
                    {
                        out = Some(SessionEffect::CopyToClipboard { text });
                    }
                }
                chat::ChatEffect::OpenMedia { turn, slot } => {
                    if let Some((_, item)) = self.chat.image_hit_item(turn, slot) {
                        let items = self.chat.image_inventory();
                        out = Some(SessionEffect::OpenMediaViewer {
                            items,
                            selected: Some(item.0),
                        });
                    }
                }
                chat::ChatEffect::LoadMedia { hashes } => {
                    out = Some(SessionEffect::LoadMedia { hashes });
                }
            }
        }
        out
    }

    /// Sync the compose-side attachment surface: the pending attachments (the
    /// attach strip). When the probe set changed this returns the re-probe
    /// effect for the caller to send alongside the message's own effect.
    ///
    /// The pending list is authoritative: attachments enter it by being picked
    /// in the finder, dropped, pasted, or read off the clipboard, and the buffer
    /// text carries none. When the list's path set differs from the last issued
    /// probe, the whole set is re-probed (preserving the probes of surviving
    /// paths).
    fn sync_compose(&mut self) -> Option<SessionEffect> {
        let paths: Vec<String> = self.pending.iter().map(|a| a.path.clone()).collect();
        // Re-probe whenever the set differs from the last issued probe — a new
        // attachment or a removal. An attachment is pushed straight into
        // `pending`, so the two path vectors can agree while the probe is still
        // outstanding.
        if paths != self.requested_probes {
            self.pending_token = self.pending_token.wrapping_add(1);
            self.requested_probes = paths.clone();
            if !paths.is_empty() {
                return Some(SessionEffect::ProbeAttachments {
                    token: self.pending_token,
                    paths,
                });
            }
        }
        None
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
mod tests;

#[cfg(test)]
mod compose_tests;
