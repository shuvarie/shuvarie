use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use ratatui::prelude::*;
use shuvarie_core::catalog::RegistrySource;
use shuvarie_core::{
    Connections, DEFAULT_NOTIFY_ERROR_SOUNDS, DEFAULT_NOTIFY_SOUNDS, DetectedProvider,
    Event as CoreEvent, KeyAction, KeysConfig, Model, NotifyPrefs, RegistriesConfig, ThemeSet,
    ThemeVariant, UiPrefs,
};
use termina::escape::csi::{Csi, Mode, ThemeMode};
use termina::escape::osc::{ColorOrQuery, DynamicColorNumber, Osc};
use termina::event::{KeyEvent, KeyEventKind, MouseButton, MouseEventKind};
use termina::{Event as TermEvent, PlatformTerminal};
use tokio::sync::mpsc::Sender;

use crate::tui::event::Event;
use crate::tui::utils::KeyMap;

use super::add_decision_provider::{
    AddDecisionProviderForm, AddDecisionProviderMessage, AddDecisionProviderOutcome,
};
use super::add_provider::{
    AddProviderForm, AddProviderMessage, AddProviderOutcome, AddProviderStage, fullscreen_rect,
};
use super::assisted_by::{AssistedByEffect, AssistedByMessage, AssistedByPopup};
use super::attach::{
    AttachEffect, AttachFinder, AttachMessage, DirPrompt, DirPromptEffect, DirPromptMessage, Roots,
};
use super::auth::{AuthMessage, AuthPopup};
use super::codemode::{CodemodeEditor, CodemodeEffect, CodemodeMessage, CodemodePrefs};
use super::command_menu::{CommandMenu, CommandMenuMessage};
use super::commands::{CommandAction, CommandRef};
use super::components::TextAreaMessage;
use super::confirm_quit::{ConfirmQuit, ConfirmQuitEffect, ConfirmQuitMessage};
use super::context::UpdateCtx;
use super::history_search::{HistorySearch, HistorySearchEffect, HistorySearchMessage};
use super::manage_attachments::{
    ManageAttachments, ManageAttachmentsEffect, ManageAttachmentsMessage,
};
use super::model_picker::{ModelPicker, ModelPickerEffect, ModelPickerMessage};
use super::notify;
use super::peak_table::{PeakTableEffect, PeakTableMessage, PeakTablePopup};
use super::provider_scan::{ProviderScanEffect, ProviderScanMessage, ProviderScanPrompt};
use super::registry::SyncSource;
use super::scene;
use super::screensaver::{Screensaver, ScreensaverEffect, ScreensaverMessage};
use super::search::SearchMessage;
use super::session::media::MediaBytes;
use super::session::tree::{TreeEffect, TreeMessage, TreePopup};
use super::session::{
    BashMessage, ChatMessage, MouseKind, NEW_SESSION_TITLE, SessionEffect, SessionMessage,
    SessionScreen,
};
use super::session_picker::{SessionPicker, SessionPickerEffect, SessionPickerMessage};
use super::settings::{SettingsEditor, SettingsEffect, SettingsMessage};
use super::sidebar::SidebarMessage;
use super::spinner::SpinnerKind;
use super::sync_from::{SyncFromEffect, SyncFromMessage, SyncFromPicker};
use super::tabs::{self, Staged, Tab, TabBarEntry, TabId, TabKind};
use super::theme;
use super::theme_picker::{ThemePicker, ThemePickerEffect, ThemePickerMessage};
use super::title::{TitleEffect, TitleMessage, TitlePopup};
use super::todo::{TodoEffect, TodoMessage, TodoPopup};
use super::variant;
use super::viewer::{MediaViewer, MediaViewerMessage, ViewerItem};
use super::warning::{WarningMessage, WarningPopup};
use super::welcome::{Welcome, WelcomeEffect, WelcomeMessage, WelcomeStage};
use super::workspace::WorkspaceInfo;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    None,
    Welcome,
    AddProvider,
    /// Register or edit a decision-model connection. A decision model is not a
    /// generative LLM, so it has no Selune catalog entry, no transport list,
    /// and no OAuth — just one System One endpoint and a free-text model name.
    AddDecisionProvider,
    /// The `/attach` picker: a centred fuzzy finder over one directory, whose
    /// pick lands in the composer's pending attachment strip.
    Attach,
    /// The `/attach` picker's directory prompt (Ctrl+D): one line naming the
    /// directory to search next.
    AttachDir,
    /// The `/manage-attachments` dialog: the composer's pending attachments,
    /// added to, reordered, and removed from in one place.
    ManageAttachments,
    ModelPicker,
    CommandMenu,
    ConfirmQuit,
    /// The `/scan-providers` confirmation dialog: the providers whose key
    /// variables the environment holds, offered as one batch to register.
    ProviderScan,
    /// The "sync from…" picker (Ctrl+O): which copy of a registry to sync,
    /// opened over the provider or model selector.
    SyncFrom,
    SessionPicker,
    HistorySearch,
    TitleEdit,
    Tree,
    Scene,
    Variant,
    ThemePicker,
    Codemode,
    /// The `/settings` overlay: staged edits for the global and local config
    /// layers, saved with Ctrl+S.
    Settings,
    AssistedBy,
    MediaViewer,
    /// The `/screensaver` scene: the welcome art fullscreen over a live
    /// session, dismissed by a key press.
    Screensaver,
    Todos,
    /// The `/peak-table` popup: the active model's peak/off-peak windows (only
    /// reachable while the catalog declares a schedule).
    PeakTable,
}

pub enum AppMessage {
    OpenCommandMenu,
    /// Cycle the active model's reasoning-effort variant (Ctrl+T).
    CycleModelVariant,
    RequestQuit,
    ConfirmQuit,
    CancelQuit,
    Resized {
        rows: u16,
        cols: u16,
    },
    Session(SessionMessage),
    /// A message about one tab: its stream, its session row, its roster. Applied
    /// to that tab even while another is on screen (see [`App::apply_to_tab`]).
    /// Boxed: the session messages are far larger than any other variant.
    Tab {
        tab: TabId,
        msg: Box<AppMessage>,
    },
    /// Move to the next (`Alt+Right`) or previous (`Alt+Left`) tab, wrapping at
    /// either end of the strip.
    CycleTab {
        forward: bool,
    },
    /// Show the tab at this position in the strip (`Ctrl+1` … `Ctrl+9`).
    GotoTab {
        position: usize,
    },
    /// Move to the next (`Ctrl+Alt+Right`) or previous (`Ctrl+Alt+Left`) scene
    /// in the configured set, wrapping at either end of it. Scenes that cannot
    /// be entered mid-session are stepped over rather than refused.
    CycleScene {
        forward: bool,
    },
    AddProvider(AddProviderMessage),
    AddDecisionProvider(AddDecisionProviderMessage),
    ModelPicker(ModelPickerMessage),
    CommandMenu(CommandMenuMessage),
    Welcome(WelcomeMessage),
    SessionPicker(SessionPickerMessage),
    /// The `/scan-providers` dialog: register the detected providers, or walk
    /// away from them.
    ProviderScan(ProviderScanMessage),
    /// A tab's core was spawned (reply to [`AppEffect::SpawnTab`]): open the tab
    /// and show it. The sender is the new core's, cloned from its handle.
    TabOpened {
        root: PathBuf,
        cmd_tx: Sender<shuvarie_core::Command>,
    },
    /// A tab could not be opened (reply to [`AppEffect::SpawnTab`]): report why
    /// on the tab the user is looking at, and leave the strip alone.
    TabOpenFailed {
        root: PathBuf,
        error: String,
    },
    /// Drop a closed tab from the strip (the loop has already stopped its core).
    TabClosed {
        id: TabId,
    },
    Tree(TreeMessage),
    Scene(scene::SceneMessage),
    Variant(variant::VariantMessage),
    Theme(ThemePickerMessage),
    Codemode(CodemodeMessage),
    Settings(SettingsMessage),
    /// A `/settings` snapshot arrived from the core (the reply to opening the
    /// overlay, or the fresh state after a save).
    SettingsLoaded {
        snapshot: Box<shuvarie_core::SettingsSnapshot>,
    },
    AssistedBy(AssistedByMessage),
    /// The media viewer overlay: navigation and dismiss.
    MediaViewer(MediaViewerMessage),
    /// The `/screensaver` scene: the welcome art fullscreen over a session,
    /// dismissed by a key press (Ctrl+C asks to quit instead).
    Screensaver(ScreensaverMessage),
    /// The `/todo` popup: walking the session's todo list.
    Todos(TodoMessage),
    /// Attachment blob bytes arrived from core (the chat pane's media and
    /// the viewer's display cache share this channel). Mapped from
    /// `CoreEvent::AttachmentMedia`.
    MediaArrived(Vec<(String, Option<MediaBytes>)>),
    /// The "sync from…" picker: navigation, the pick, and its dismiss.
    SyncFrom(SyncFromMessage),
    /// The configured scene set (startup), for the switcher; `warnings`
    /// carries one message per same-level scene conflict.
    ScenesLoaded {
        scenes: Vec<shuvarie_core::scenes::SceneListEntry>,
        default: Option<String>,
        warnings: Vec<String>,
    },
    /// The session's scene changed (`None` = built-in Default).
    SceneChanged {
        name: Option<String>,
    },
    HistorySearch(HistorySearchMessage),
    TitlePopup(TitleMessage),
    ConfigSaved,
    ConfigError {
        error: String,
    },
    /// A registry's sync (from either selector popup) succeeded.
    RegistryLoaded {
        registry: String,
        providers: Vec<selune::Provider>,
    },
    /// A registry's sync failed.
    RegistryError {
        registry: String,
        error: String,
    },
    ModelsLoaded {
        provider_name: String,
        models: Vec<Model>,
    },
    ModelsError {
        provider_name: String,
        error: String,
    },
    SessionsLoaded {
        sessions: Vec<shuvarie_core::SessionSummary>,
    },
    /// The freshly loaded session tree for the `/tree` popup.
    SessionTree {
        session: shuvarie_core::Session,
    },
    SessionLoaded {
        id: uuid::Uuid,
        title: String,
        session: shuvarie_core::Session,
    },
    SessionCreated {
        id: uuid::Uuid,
        title: String,
        scene: Option<String>,
    },
    SessionTitleChanged {
        id: uuid::Uuid,
        title: String,
    },
    SessionDeleted {
        id: uuid::Uuid,
    },
    SessionLocked,
    SessionError {
        error: String,
    },
    LspStatus {
        servers: Vec<shuvarie_core::LspStatus>,
    },
    LspDiagnostics {
        path: String,
        diagnostics: Vec<shuvarie_core::DiagnosticInfo>,
    },
    LspError {
        error: String,
    },
    McpStatus {
        servers: Vec<shuvarie_core::McpStatus>,
    },
    McpError {
        error: String,
    },
    SkillsLoaded {
        skills: Vec<shuvarie_core::Skill>,
        warnings: Vec<shuvarie_core::SkillWarning>,
    },
    CustomCommandsLoaded {
        commands: Vec<shuvarie_core::CustomCommand>,
        warnings: Vec<shuvarie_core::CustomCommandWarning>,
    },
    ShellWarning {
        message: String,
    },
    Auth(AuthMessage),
    Warning(WarningMessage),
    PeakTable(PeakTableMessage),
    Attach(AttachMessage),
    AttachDir(DirPromptMessage),
    ManageAttachments(ManageAttachmentsMessage),
    /// The render loop's spinner wake: refresh the animated spinner renders.
    SpinnerUpdate,
    /// The render loop's scrollbar wake: repeat a held track press, or repaint
    /// the idle fade.
    ScrollbarTick,
    /// The render loop's countdown wake: refresh the sidebar's peak/off-peak
    /// countdown.
    PeakTick,
    /// The workspace's watched `.git/HEAD` file changed (a checkout or
    /// branch switch made outside the TUI): the sidebar re-reads the branch
    /// label.
    BranchChanged,
    PickerRefresh,
    /// The terminal reported its color scheme: a theme mode report (mode 2031
    /// notification) or an OSC 11 background color report. Auto-resolved
    /// themes repaint for a new mode and the session cover follows the tone.
    TerminalScheme(theme::SchemeReport),
}

impl AppMessage {
    /// [`AppMessage::Tab`], boxed.
    fn for_tab(tab: TabId, msg: AppMessage) -> Self {
        Self::Tab {
            tab,
            msg: Box::new(msg),
        }
    }
}

#[derive(Debug)]
pub enum AppEffect {
    Quit,
    CopyToClipboard(String),
    /// Open a tab: spawn a core for `path` (the active tab's workspace when
    /// `None`) and show it. Only the render loop can carry this out — it owns
    /// the spawner — and it reports back with [`AppMessage::TabOpened`].
    SpawnTab {
        path: Option<PathBuf>,
    },
    /// Stop a tab's agent and drop the tab. The render loop removes the App's
    /// sender first, then drops its own and waits for the core to finish.
    CloseTab {
        id: TabId,
    },
    /// Launch the OAuth verification URL in the platform browser.
    OpenBrowser(String),
    /// Tell the user something through the terminal's desktop notification
    /// (`body`) and/or by playing an audio file (`sounds`: the candidates to
    /// try, in order, of which the first that exists is played; empty plays
    /// nothing). A turn finishing, failing, or blocking on the user all notify.
    /// Either half may be absent when its prefs are off. The render loop, which
    /// owns the terminal, emits it — see [`App::take_pending_effects`].
    Notify {
        body: Option<String>,
        sounds: Vec<PathBuf>,
    },
    /// Ask the terminal for its background color (OSC 11): sent after a theme
    /// mode report, which names only dark or light, so the session cover mixes
    /// against the terminal's exact new tone.
    QueryBackground,
}

pub struct App {
    pub ctx: UpdateCtx,
    pub overlay: Overlay,
    /// The active tab's screen. Every other tab's is parked in `tabs` (see
    /// [`App::set_active`]), so this stays the single place a message handler
    /// has to look for "the session the user is watching".
    pub session: SessionScreen,
    /// Every tab, in bar order. The active tab's `screen` is `None`: it is
    /// staged into `session`.
    pub tabs: Vec<Tab>,
    /// The tab whose screen is staged into `session`.
    active: TabId,
    /// The next id to hand out. Ids are never reused, so a message still in
    /// flight for a closed tab can never land in its successor.
    next_tab_id: usize,
    /// The next `/btw` fork id. Handed to the core with the side-question
    /// command and carried by every side update and ask, so several forks can
    /// run at once and each lands in its own tab.
    next_side_id: u64,
    /// Set while a background tab's message is being applied: its state has been
    /// staged into the working slots, so `active` no longer describes what is
    /// there. Handlers that would act on app-wide UI — a picker, a popup — check
    /// this before doing so.
    staged_tab: Option<TabId>,
    /// The `[ui]` prefs a newly opened tab's screen is built from, so a second
    /// tab looks exactly like the first.
    ui: UiPrefs,
    /// The config's `keys { … }` bindings, resolved once and shared by the app
    /// and every tab's screen.
    keys: KeyMap,
    /// The image protocol resolved at startup, for the same rebuild.
    image_protocol: shuvarie_core::ImageProtocol,
    /// The protocol auto-detection picked at startup, kept so resetting
    /// `ui.image.protocol` to auto can return to it after an explicit choice.
    detected_image_protocol: shuvarie_core::ImageProtocol,
    /// The last known viewport width, so an incoming tab's sidebar starts sized
    /// instead of at whatever width it was parked with.
    viewport_cols: u16,
    pub command_menu: CommandMenu,
    pub welcome: Welcome,
    pub confirm_quit: ConfirmQuit,
    pub provider_scan: ProviderScanPrompt,
    /// The "sync from…" picker and where it goes back to when it closes.
    pub sync_from: SyncFromPicker,
    sync_from_return: Overlay,
    pub add_provider_form: Option<AddProviderForm>,
    /// The decision-provider dialog. Its fields are plain strings, so the form
    /// exists only while the overlay is open.
    pub add_decision_provider_form: Option<AddDecisionProviderForm>,
    pub model_picker: ModelPicker,
    pub session_picker: SessionPicker,
    pub tree_popup: TreePopup,
    pub scene_picker: scene::ScenePicker,
    pub variant_picker: variant::VariantPicker,
    pub history_search: HistorySearch,
    pub title_popup: TitlePopup,
    pub assisted_by: AssistedByPopup,
    pub theme_picker: ThemePicker,
    pub codemode_editor: CodemodeEditor,
    /// The `/codemode` switches the overlays last reported, so reopening the
    /// popup shows what the config file holds rather than what it held when
    /// the App started. The editor keeps its own copy while open.
    codemode_prefs: CodemodePrefs,
    /// The `/settings` overlay: staged edits for the global and local config
    /// layers.
    pub settings_editor: SettingsEditor,
    /// Whether a `/settings` save is in flight.
    settings_saving: bool,
    pub todo_popup: TodoPopup,
    /// The `/peak-table` popup: the active model's peak/off-peak windows.
    pub peak_table: PeakTablePopup,
    /// The `/attach` picker: a centred fuzzy finder over one directory.
    pub attach: AttachFinder,
    /// The picker's directory prompt (Ctrl+D).
    pub attach_dir: DirPrompt,
    /// The `/manage-attachments` dialog: the strip as a reorderable list.
    pub manage_attachments: ManageAttachments,
    pub warning: WarningPopup,
    pub auth: AuthPopup,
    pub models: HashMap<String, Vec<Model>>,
    registries: RegistriesConfig,
    pending_model_pick: Option<String>,
    /// The configured scene set (built-in Default first) for the switcher.
    /// The active tab's scene set (`Tab::scenes` for the others).
    scene_entries: Vec<shuvarie_core::scenes::SceneListEntry>,
    /// The scene new sessions start under (`None` = built-in Default).
    /// The active tab's (`Tab::scene_default` for the others).
    scene_default: Option<String>,
    /// The session's current scene (`None` = built-in Default).
    current_scene: Option<String>,
    /// Every selectable theme for the picker (the unset default first).
    theme_choices: Vec<shuvarie_core::ThemeChoice>,
    /// The merged theme definitions (built-ins plus `themes { … }` and
    /// `themes.d`), kept so auto-resolved themes can be re-resolved when the
    /// terminal's color scheme changes.
    theme_set: ThemeSet,
    /// The current `ui.theme` pref (`None` = the unset default).
    current_theme_pref: Option<String>,
    /// The palette painted before the picker opened, restored on cancel.
    theme_backup: Option<shuvarie_core::ThemeColors>,
    /// The fullscreen media viewer overlay (the `/images` slash command, or
    /// a click on an image region).
    pub media_view: MediaViewer,
    /// The `/screensaver` scene (the slash command of the same name): the
    /// welcome art over a live session.
    pub screensaver: Screensaver,
    /// The notification prefs (`ui.notify`): the turn-finish and prompt notices.
    notify: NotifyPrefs,
    /// Notifications `update` queued for the render loop. Kept out of the
    /// single `AppEffect` return slot so a note is never dropped by a competing
    /// effect (the media load a stream end can carry); the render loop drains
    /// them with [`App::take_pending_effects`].
    pending_effects: Vec<AppEffect>,
    /// The tab [`AppMessage::TabOpened`] just created, taken by the render loop
    /// so it can register that tab's core. An outbox rather than a return value
    /// because `update` hands back one effect slot, which the switch may already
    /// be using.
    opened_tab: Option<TabId>,
    quit: bool,
}

/// Resolve the active connection's model context window from the Selune
/// catalog — the same lookup the core task uses for its context budget.
fn catalog_context_length(connections: &Connections) -> Option<u64> {
    let active = connections.active.as_ref()?;
    let model = active.model.as_deref()?;
    let id = connections
        .providers
        .get(&active.provider)
        .and_then(|pc| pc.catalog_id())?;
    let providers = shuvarie_core::catalog::providers();
    let provider = shuvarie_core::catalog::find_provider(&providers, id)?;
    shuvarie_core::catalog::context_length(provider, model).map(|c| c.max(0) as u64)
}

/// The peak/off-peak schedule governing the active model, from the Selune
/// catalog. `None` without an active provider/model, when the connection
/// resolves to no catalog provider, or when neither the provider nor the model
/// declares peak windows (or the model opts out with an empty list).
fn catalog_peaks(connections: &Connections) -> Option<shuvarie_core::peaks::PeakSchedule> {
    let active = connections.active.as_ref()?;
    let model = active.model.as_deref()?;
    let id = connections
        .providers
        .get(&active.provider)
        .and_then(|pc| pc.catalog_id())?;
    let providers = shuvarie_core::catalog::providers();
    let provider = shuvarie_core::catalog::find_provider(&providers, id)?;
    shuvarie_core::peaks::PeakSchedule::resolve(provider, model)
}

/// The catalog's human-readable name for a model id (e.g. `Claude Sonnet 4.5`),
/// or `None` when the connection resolves to no catalog provider or the
/// catalog names no such model. The id stays the wire value; this is only
/// the label a UI shows for it.
fn catalog_model_display_name(
    connections: &Connections,
    provider_id: &str,
    model: &str,
) -> Option<String> {
    let pc = connections.providers.get(provider_id)?;
    let catalog_id = pc.catalog_id()?;
    let providers = shuvarie_core::catalog::providers();
    let provider = shuvarie_core::catalog::find_provider(&providers, catalog_id)?;
    shuvarie_core::catalog::model_display_name(provider, model).map(str::to_string)
}

/// The label the status row shows for a model: the catalog's display name when
/// it has one, else the live listing's, else the model id itself. The id stays
/// the wire value; this is only the label a UI shows for it.
fn model_display_label(
    connections: &Connections,
    live: &HashMap<String, Vec<Model>>,
    provider_id: &str,
    model: &str,
) -> Option<String> {
    let catalog_name = catalog_model_display_name(connections, provider_id, model);
    let live_name = live
        .get(provider_id)
        .and_then(|models| {
            models
                .iter()
                .find(|m| m.id == model)
                .and_then(|m| m.name.clone())
        })
        .filter(|name| !name.is_empty());
    catalog_name
        .or(live_name)
        .or_else(|| Some(model.to_string()))
}

/// The active model's reasoning-effort variants from the Selune catalog, in
/// declared order — the list the `/variant` selector and its argument
/// validate against. `None` without an active provider/model or when the
/// catalog model declares no variants.
fn catalog_variants(connections: &Connections) -> Option<Vec<String>> {
    let active = connections.active.as_ref()?;
    let model = active.model.as_deref()?;
    let id = connections
        .providers
        .get(&active.provider)
        .and_then(|pc| pc.catalog_id())?;
    let providers = shuvarie_core::catalog::providers();
    let provider = shuvarie_core::catalog::find_provider(&providers, id)?;
    let entry = shuvarie_core::catalog::find_model(provider, model)?;
    let variants = shuvarie_core::catalog::model_variants(entry);
    (!variants.is_empty()).then(|| variants.to_vec())
}

/// Cap on the characters taken from a prompt or a failure message for a
/// notification body: enough for the gist, short of a wall of text in the toast
/// (and well inside the terminals' notification-length limits).
const NOTIFY_BODY_CHARS: usize = 160;

/// How often the render loop refreshes the peak/off-peak countdown. The line
/// shows whole minutes, so a quarter-minute tick keeps the displayed value at
/// most that far behind while redrawing rarely.
const PEAK_REFRESH: Duration = Duration::from_secs(15);

/// The first line of `text`, trimmed and capped for a notification body. A
/// failure message and a permission ask are both often several lines of
/// detail; the toast only carries the opening line.
fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    line.chars().take(NOTIFY_BODY_CHARS).collect()
}

/// The toast body for a turn that blocked on the user: what it is waiting on
/// and, when the prompt carries one, the detail's gist.
fn waiting_body(waiting_on: &str, detail: Option<&str>) -> String {
    let detail = detail.map(first_line).unwrap_or_default();
    if detail.is_empty() {
        format!("Shuvarie — waiting for {waiting_on}")
    } else {
        format!("Shuvarie — waiting for {waiting_on}: {detail}")
    }
}

/// The gist of a question prompt for a notification body: the header when the
/// model gave one (short by design), else the question text. `None` when the
/// prompt carries no question at all.
fn question_gist(questions: &[shuvarie_core::QuestionPrompt]) -> Option<&str> {
    let prompt = questions.first()?;
    Some(if prompt.header.trim().is_empty() {
        prompt.question.as_str()
    } else {
        prompt.header.as_str()
    })
}

/// Whether a core event is about the user's setup rather than a tab's agent: the
/// catalog and its fetches, the saved config, an OAuth login, and the answers to
/// interactive commands — which only the tab on screen can have issued, since the
/// user had to be looking at it to ask.
///
/// Listed by exception on purpose: a new core event defaults to belonging to its
/// tab, and the damage of that being wrong is a notice reaching one tab instead
/// of every tab's chat being overwritten by another's stream.
fn core_event_is_global(event: &CoreEvent) -> bool {
    matches!(
        event,
        CoreEvent::Pong
            | CoreEvent::ModelsLoaded { .. }
            | CoreEvent::ModelsError { .. }
            | CoreEvent::ConfigSaved
            | CoreEvent::ConfigError { .. }
            | CoreEvent::SettingsLoaded { .. }
            | CoreEvent::RegistryLoaded { .. }
            | CoreEvent::RegistryError { .. }
            | CoreEvent::ShellWarning { .. }
            | CoreEvent::AuthPrompt { .. }
            | CoreEvent::AuthSuccess { .. }
            | CoreEvent::AuthFailed { .. }
            | CoreEvent::SessionsLoaded { .. }
            | CoreEvent::SessionTree { .. }
            | CoreEvent::SearchResults { .. }
            | CoreEvent::SearchError { .. }
    )
}

/// The status-row state a session screen is built with: the active provider and
/// model. Every tab is built with the same one, because a connection is the
/// user's, not a tab's — a tab picks *what it works on*, not which model runs.
#[derive(Default)]
struct ScreenConfig {
    provider: Option<String>,
    model: Option<String>,
    model_display: Option<String>,
    variant: Option<String>,
    context_length: Option<u64>,
    peaks: Option<shuvarie_core::peaks::PeakSchedule>,
}

/// Builds a session screen in the state a tab starts in: the workspace it shows
/// in its sidebar, the model it reports in its status row, and the prefs every
/// screen of this run shares.
///
/// Shared by the first tab ([`App::new`]) and every later one
/// ([`App::open_tab`]), so a tab opened later is indistinguishable from the one
/// the app started with.
fn build_screen(
    ui: &UiPrefs,
    keys: &KeyMap,
    image_protocol: shuvarie_core::ImageProtocol,
    viewport_cols: u16,
    workspace: WorkspaceInfo,
    config: ScreenConfig,
) -> SessionScreen {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::SetKeyMap { keys: keys.clone() });
    screen.update(SessionMessage::UpdateConfig {
        provider: config.provider,
        model: config.model,
        model_display: config.model_display,
        variant: config.variant,
        context_length: config.context_length,
        peaks: config.peaks,
    });
    screen
        .sidebar
        .update(SidebarMessage::SetPref { pref: ui.sidebar });
    screen.update(SessionMessage::SetCopyOnSelect {
        enabled: ui.copy_on_select,
    });
    screen.sidebar.update(SidebarMessage::SetWidth {
        cols: viewport_cols,
    });
    screen
        .sidebar
        .update(SidebarMessage::SetWorkspace { workspace });
    screen.update(SessionMessage::Chat(ChatMessage::ImageConfig {
        cell_size: ui.image.cell_size,
        protocol: Some(image_protocol),
    }));
    screen
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ui: UiPrefs,
        keys: KeysConfig,
        codemode_prefs: CodemodePrefs,
        theme: shuvarie_core::ResolvedTheme,
        theme_set: ThemeSet,
        detected: ThemeVariant,
        registries: RegistriesConfig,
        connections: Connections,
        cmd_tx: Sender<shuvarie_core::Command>,
        viewport_cols: u16,
        workspace: WorkspaceInfo,
    ) -> Self {
        let theme_choices = theme_set.choices(detected);
        let mut welcome = Welcome::new();
        if !shuvarie_core::catalog::has_connected_providers(&connections) {
            welcome.open();
        }
        let mut warning = WarningPopup::new();
        if !theme.warnings.is_empty() {
            warning.open(theme.warnings.join("\n"));
        }
        theme::init(theme);

        let initial_provider = connections.active.as_ref().map(|a| a.provider.clone());
        let initial_model = connections.active.as_ref().and_then(|a| a.model.clone());
        let initial_variant = connections.active.as_ref().and_then(|a| a.variant.clone());
        let initial_display = initial_provider
            .as_deref()
            .and_then(|id| connections.providers.get(id).map(|p| p.name.clone()));
        // The label the status row shows for the model: the catalog's display
        // name when it has one, else the live listing's, else the model id.
        let initial_model_display = initial_provider
            .as_deref()
            .zip(initial_model.as_deref())
            .and_then(|(provider, model)| {
                model_display_label(&connections, &HashMap::new(), provider, model)
            });
        let initial_context_length = catalog_context_length(&connections);
        let initial_peaks = catalog_peaks(&connections);
        let current_theme_pref = ui.theme.clone();
        // One resolution of the image settings for both the chat pane and
        // the fullscreen viewer. tui.rs resolved auto-detection into
        // `protocol` before constructing the App; a raw-config construction
        // (tests) defaults to halfblocks.
        let image_protocol = ui
            .image
            .protocol
            .unwrap_or(shuvarie_core::ImageProtocol::Halfblocks);
        let image_cell = ui
            .image
            .cell_size
            .map(|(width, height)| ratatui_image::FontSize::new(width, height))
            .unwrap_or_else(|| ratatui_image::FontSize::new(8, 16));
        let notify = ui.notify.clone();
        let keys = KeyMap::new(keys);
        // The first tab: the workspace the process was started in, driven by the
        // core `main` already spawned.
        let first_tab = TabId::new(0);
        let root = workspace.path.clone();
        let screen = build_screen(
            &ui,
            &keys,
            image_protocol,
            viewport_cols,
            workspace,
            ScreenConfig {
                provider: initial_display,
                model: initial_model,
                model_display: initial_model_display,
                variant: initial_variant,
                context_length: initial_context_length,
                peaks: initial_peaks,
            },
        );
        Self {
            ctx: UpdateCtx::new(connections, cmd_tx.clone()),
            overlay: if welcome.open {
                Overlay::Welcome
            } else {
                Overlay::None
            },
            session: screen,
            tabs: vec![Tab {
                id: first_tab,
                kind: TabKind::Session,
                root,
                scene: None,
                scenes: Vec::new(),
                scene_default: None,
                cmd_tx,
                screen: None,
            }],
            active: first_tab,
            next_tab_id: 1,
            next_side_id: 0,
            staged_tab: None,
            ui,
            keys,
            image_protocol,
            detected_image_protocol: shuvarie_core::ImageProtocol::detect(),
            viewport_cols,
            command_menu: CommandMenu::new(),
            welcome,
            confirm_quit: ConfirmQuit::new(),
            provider_scan: ProviderScanPrompt::new(),
            sync_from: SyncFromPicker::new(),
            sync_from_return: Overlay::None,
            add_provider_form: None,
            add_decision_provider_form: None,
            model_picker: ModelPicker::new(),
            session_picker: SessionPicker::new(),
            tree_popup: TreePopup::new(),
            scene_picker: scene::ScenePicker::new(),
            variant_picker: variant::VariantPicker::new(),
            history_search: HistorySearch::new(),
            title_popup: TitlePopup::new(),
            assisted_by: AssistedByPopup::new(),
            theme_picker: ThemePicker::new(),
            codemode_editor: CodemodeEditor::new(),
            codemode_prefs,
            settings_editor: SettingsEditor::new(),
            settings_saving: false,
            todo_popup: TodoPopup::new(),
            peak_table: PeakTablePopup::new(),
            attach: AttachFinder::new(),
            attach_dir: DirPrompt::new(),
            manage_attachments: ManageAttachments::new(),
            media_view: MediaViewer::new(image_cell, image_protocol),
            screensaver: Screensaver::new(),
            theme_choices,
            theme_set,
            current_theme_pref,
            theme_backup: None,
            warning,
            auth: AuthPopup::new(),
            models: HashMap::new(),
            registries,
            pending_model_pick: None,
            scene_entries: Vec::new(),
            scene_default: None,
            current_scene: None,
            notify,
            pending_effects: Vec::new(),
            opened_tab: None,
            quit: false,
        }
    }

    /// Record that the app should quit (set when `update` returns `Quit`).
    pub fn mark_quit(&mut self) {
        self.quit = true;
    }

    /// Whether the tab bar has anything to say: with a single tab there is
    /// nothing to choose between, and the session keeps the row.
    fn shows_tab_bar(&self) -> bool {
        self.tabs.len() > 1
    }

    /// The screen a tab owns: the active tab's is staged into `self.session`
    /// while the others live in the strip.
    fn tab_screen<'a>(&'a self, tab: &'a Tab) -> Option<&'a SessionScreen> {
        if tab.id == self.active {
            Some(&self.session)
        } else {
            tab.screen.as_ref()
        }
    }

    /// Whether any tab's agent still has work in flight (streaming, running a
    /// tool, waiting on the user, or a running `/btw` fork).
    fn any_agent_running(&self) -> bool {
        self.tabs
            .iter()
            .any(|tab| self.tab_screen(tab).is_some_and(screen_agent_running))
    }

    fn active_index(&self) -> usize {
        self.tabs
            .iter()
            .position(|tab| tab.id == self.active)
            .unwrap_or(0)
    }

    /// Switches to the tab at `position` in the strip; out of range is a no-op.
    /// The session being left has its scroll persisted first, exactly as a
    /// session switch does.
    fn switch_to_position(&mut self, position: usize) {
        let Some(id) = self.tabs.get(position).map(|tab| tab.id) else {
            return;
        };
        if id == self.active {
            return;
        }
        self.save_scroll();
        self.set_active(id);
    }

    /// Makes `id` the active tab, or does nothing when there is no such tab.
    ///
    /// The swap is what makes tabs cheap: the App keeps one screen slot, and
    /// switching parks the outgoing tab's screen (with its scene, and with its
    /// core's sender going to `ctx`) back into the strip while staging the
    /// incoming one. Pure — the caller persists any scroll position first.
    fn set_active(&mut self, id: TabId) {
        if id == self.active {
            return;
        }
        let Some(target) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        // Park the tab being left first: `stage` needs the incoming tab's own
        // screen to be parked, which is exactly the invariant the active tab
        // breaks on purpose.
        let previous = self.active_index();
        let Some(outgoing) = self.stage(target) else {
            return;
        };
        self.park(previous, outgoing);
        self.active = id;
        // A parked screen kept the width it was last painted at, and no resize
        // arrives just because a tab came back.
        self.session.sidebar.update(SidebarMessage::SetWidth {
            cols: self.viewport_cols,
        });
    }

    /// Stages the tab at `position` into the App's working slots (`session`,
    /// `current_scene`, `scene_entries`, `scene_default`, `ctx.cmd_tx`),
    /// returning the state that was there before so the caller can put it back.
    ///
    /// This is how tabs stay cheap: there is one set of working slots, so every
    /// handler keeps reading `self.session` and sending through `self.ctx`
    /// without knowing which tab — or whether more than one — exists. It is also
    /// how a background tab's message is applied ([`App::apply_to_tab`]).
    fn stage(&mut self, position: usize) -> Option<Staged> {
        let incoming = self.tabs.get_mut(position)?.screen.take()?;
        let staged = Staged {
            screen: std::mem::replace(&mut self.session, incoming),
            scene: std::mem::replace(&mut self.current_scene, self.tabs[position].scene.take()),
            scenes: std::mem::replace(
                &mut self.scene_entries,
                std::mem::take(&mut self.tabs[position].scenes),
            ),
            scene_default: std::mem::replace(
                &mut self.scene_default,
                self.tabs[position].scene_default.take(),
            ),
            cmd_tx: std::mem::replace(&mut self.ctx.cmd_tx, self.tabs[position].cmd_tx.clone()),
        };
        Some(staged)
    }

    /// Parks the state `stage` handed out — the tab being left — into the tab at
    /// `position`, leaving the working slots holding the tab that was just
    /// staged there. The switch half of [`App::stage`]; see [`App::restore`] for
    /// the other reading.
    fn park(&mut self, position: usize, staged: Staged) {
        let Some(tab) = self.tabs.get_mut(position) else {
            return;
        };
        tab.screen = Some(staged.screen);
        tab.scene = staged.scene;
        tab.scenes = staged.scenes;
        tab.scene_default = staged.scene_default;
        // `staged.cmd_tx` is the left tab's core; that tab already holds it.
    }

    /// Swaps the working slots back with `staged`: the tab at `position` takes
    /// back the state it had while it was staged, and the working slots take the
    /// state `stage` handed out. The message half of [`App::stage`], used by
    /// [`App::apply_to_tab`]; [`App::park`] is the switch half.
    fn restore(&mut self, position: usize, staged: Staged) {
        let Some(tab) = self.tabs.get_mut(position) else {
            return;
        };
        tab.screen = Some(std::mem::replace(&mut self.session, staged.screen));
        tab.scene = std::mem::replace(&mut self.current_scene, staged.scene);
        tab.scenes = std::mem::replace(&mut self.scene_entries, staged.scenes);
        tab.scene_default = std::mem::replace(&mut self.scene_default, staged.scene_default);
        self.ctx.cmd_tx = staged.cmd_tx;
    }

    /// Whether the state in the working slots is the active tab's. False while a
    /// background tab's message is being applied.
    fn foreground(&self) -> bool {
        self.staged_tab.is_none()
    }

    /// Applies a message that belongs to `tab`, staging that tab first when it
    /// is not the one on screen.
    ///
    /// Staging is transparent to the handlers: a background tab's stream fills
    /// *its* chat pane, its session row lands in *its* screen, and the commands
    /// its handlers send go to *its* core. A message for a tab that has since
    /// been closed is dropped — a turn in flight is not an error.
    fn apply_to_tab(&mut self, tab: TabId, msg: AppMessage) -> Option<AppEffect> {
        if tab == self.active {
            return self.update(msg);
        }
        let position = self.tabs.iter().position(|candidate| candidate.id == tab)?;
        let staged = self.stage(position)?;
        self.staged_tab = Some(tab);
        let effect = self.update(msg);
        self.staged_tab = None;
        if self.tabs.iter().any(|candidate| candidate.id == tab) {
            self.restore(position, staged);
        } else {
            // The staged tab closed itself while its state was in the working
            // slots (a `/btw` tab's Escape): there is no slot left to hand the
            // outer state back to, so put it in place directly.
            self.session = staged.screen;
            self.current_scene = staged.scene;
            self.scene_entries = staged.scenes;
            self.scene_default = staged.scene_default;
            self.ctx.cmd_tx = staged.cmd_tx;
        }
        effect
    }

    /// The tab whose core the process spawned at startup. A tab opened later
    /// reports through its own receiver; this one's events are the only ones the
    /// render loop reads, so they are tagged with this id.
    pub fn first_tab(&self) -> TabId {
        self.tabs.first().map_or(self.active, |tab| tab.id)
    }

    /// The scene a tab starts its sessions under, read from whichever copy is
    /// authoritative: the working slot for the active tab, the parked tab
    /// otherwise.
    fn tab_scene_default(&self, tab: TabId) -> Option<String> {
        if tab == self.active {
            return self.scene_default.clone();
        }
        self.tabs
            .iter()
            .find(|candidate| candidate.id == tab)
            .and_then(|candidate| candidate.scene_default.clone())
    }

    /// Adds a tab for `root`, driven by `cmd_tx`.
    ///
    /// The async half — spawning the core — belongs to the render loop, which
    /// owns the spawner. [`AppMessage::TabOpened`] is the reply that calls this
    /// and switches over, so the tab only exists once its agent does.
    pub(crate) fn open_tab(
        &mut self,
        root: PathBuf,
        cmd_tx: Sender<shuvarie_core::Command>,
    ) -> TabId {
        let id = TabId::new(self.next_tab_id);
        self.next_tab_id += 1;
        let screen = build_screen(
            &self.ui,
            &self.keys,
            self.image_protocol,
            self.viewport_cols,
            WorkspaceInfo::detect_at(&root),
            self.screen_config(),
        );
        self.tabs.push(Tab {
            id,
            kind: TabKind::Session,
            root,
            scene: self.scene_default.clone(),
            // The new core re-reports its own set (`ScenesLoaded`) once its
            // config chain is loaded; until then the tab shows the roster the
            // user already knows.
            scenes: self.scene_entries.clone(),
            scene_default: self.scene_default.clone(),
            cmd_tx,
            screen: Some(screen),
        });
        id
    }

    /// Adds a `/btw` side-question tab for fork `side_id` and makes it the
    /// active tab. The tab shares the current tab's core (`ctx.cmd_tx`) — the
    /// fork is a snapshot of that core's conversation, running on the same
    /// model, permissions, sandbox, and MCP connections — and carries no core
    /// of its own.
    fn open_side_question_tab(&mut self, side_id: u64, question: &str) -> TabId {
        let parent = self
            .tabs
            .iter()
            .find(|tab| tab.id == self.active)
            .map(|tab| match &tab.kind {
                TabKind::Session => tab.id,
                TabKind::SideQuestion { parent, .. } => *parent,
            })
            .unwrap_or(self.active);
        let label = side_question_label(question);
        let mut screen = SessionScreen::new_side_question(question.to_string(), label.clone());
        screen.update(SessionMessage::SetKeyMap {
            keys: self.keys.clone(),
        });
        let id = TabId::new(self.next_tab_id);
        self.next_tab_id += 1;
        let root = self.active_root();
        self.tabs.push(Tab {
            id,
            kind: TabKind::SideQuestion {
                id: side_id,
                parent,
                label,
            },
            root,
            scene: self.current_scene.clone(),
            scenes: self.scene_entries.clone(),
            scene_default: self.scene_default.clone(),
            cmd_tx: self.ctx.cmd_tx.clone(),
            screen: Some(screen),
        });
        self.save_scroll();
        self.set_active(id);
        id
    }

    /// The tab showing the `/btw` fork `side_id`, if it is still open. Side
    /// updates and asks are routed here by fork id rather than by the core
    /// tab that carried them.
    fn side_question_tab(&self, side_id: u64) -> Option<TabId> {
        self.tabs
            .iter()
            .find_map(|tab| (tab.side_question_id() == Some(side_id)).then_some(tab.id))
    }

    /// Whether the tab on screen (or the one being applied for) is a `/btw`
    /// side-question tab.
    fn active_is_side_question(&self) -> bool {
        let id = self.staged_tab.unwrap_or(self.active);
        self.tabs
            .iter()
            .find(|tab| tab.id == id)
            .is_some_and(Tab::is_side_question)
    }

    /// Every tab that leaves with `id`: the tab itself, plus — when it is a
    /// session tab — the side-question tabs that share its core.
    fn closing_tab_ids(&self, id: TabId) -> std::collections::HashSet<TabId> {
        let mut closing = std::collections::HashSet::new();
        closing.insert(id);
        if self
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .is_some_and(|tab| !tab.is_side_question())
        {
            for tab in &self.tabs {
                if let TabKind::SideQuestion { parent, .. } = &tab.kind
                    && *parent == id
                {
                    closing.insert(tab.id);
                }
            }
        }
        closing
    }

    /// Drops `id` from the strip, switching away first when it is the tab on
    /// screen. Its core is stopped by the render loop, which removes the App's
    /// sender here and then drops its own.
    fn close_tab(&mut self, id: TabId) {
        let Some(position) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let closing = self.closing_tab_ids(id);
        // Cancel every side fork going away through its core sender before the
        // tab is dropped (its sender is a clone of the parent core's).
        for tab in &self.tabs {
            if closing.contains(&tab.id)
                && let Some(side_id) = tab.side_question_id()
            {
                let _ = tab
                    .cmd_tx
                    .try_send(shuvarie_core::Command::CancelSideQuestion { id: side_id });
            }
        }
        if closing.contains(&self.active) {
            // Hand the screen to a neighbour that is staying. Leaving first
            // matters: the App must not still be holding a closing tab's
            // command sender when the loop stops its core.
            let next = (position + 1..self.tabs.len())
                .chain((0..position).rev())
                .map(|idx| self.tabs[idx].id)
                .find(|candidate| !closing.contains(candidate));
            self.save_scroll();
            if let Some(next) = next {
                self.set_active(next);
            }
        }
        self.tabs.retain(|tab| !closing.contains(&tab.id));
    }

    /// The status-row state a newly built screen starts with (see
    /// [`ScreenConfig`]).
    fn screen_config(&self) -> ScreenConfig {
        let active = self.ctx.connections.active.as_ref();
        ScreenConfig {
            provider: active.and_then(|a| self.provider_display_name(&a.provider)),
            model: active.and_then(|a| a.model.clone()),
            model_display: self.active_model_display(),
            variant: active.and_then(|a| a.variant.clone()),
            context_length: self.active_context_length(),
            peaks: self.active_peaks(),
        }
    }

    /// Sends a command every tab's core has to see: the active provider, the
    /// model, the theme, a config reload. Those are the user's, not a tab's, so a
    /// pick made in one tab has to reach the cores behind the others too —
    /// otherwise a background tab's next turn runs on the model the sidebar no
    /// longer shows.
    fn send_all(&self, cmd: shuvarie_core::Command) {
        for tab in &self.tabs {
            // A `/btw` tab shares its parent's core, so the sender check keeps
            // that core from receiving the same command twice.
            if tab.id != self.active && !tab.cmd_tx.same_channel(&self.ctx.cmd_tx) {
                let _ = tab.cmd_tx.try_send(cmd.clone());
            }
        }
        self.ctx.send(cmd);
    }

    /// Notifications queued by `update` that have to reach the terminal: a
    /// notice is emitted even when the same message also produces an effect (a
    /// media load), so it travels on this channel of its own rather than
    /// competing for `update`'s single effect slot. The render loop drains it
    /// right after each update.
    pub fn take_pending_effects(&mut self) -> Vec<AppEffect> {
        std::mem::take(&mut self.pending_effects)
    }

    /// The tab the last [`AppMessage::TabOpened`] created, so the render loop can
    /// register the core that was spawned for it. `None` once taken, and after a
    /// tab that failed to open.
    pub fn take_opened_tab(&mut self) -> Option<TabId> {
        self.opened_tab.take()
    }

    /// The workspace of the tab on screen: what `/newtab` inherits when it is
    /// given no directory.
    pub fn active_root(&self) -> PathBuf {
        self.tabs
            .iter()
            .find(|tab| tab.id == self.active)
            .map(|tab| tab.root.clone())
            .unwrap_or_default()
    }

    /// Resolves a `/newtab` argument into the directory the tab should run in:
    /// `~` expands to the home directory, and a relative path resolves against
    /// the directory shuvarie was started in (tabs never change the process
    /// directory, so that base is stable).
    ///
    /// Existence and "is a directory" are deliberately not checked here: the
    /// spawner does both and reports them, which is the message that reaches the
    /// user.
    pub(crate) fn tab_path(&self, arg: &str) -> PathBuf {
        let arg = arg.trim();
        if arg == "~" {
            return dirs::home_dir().unwrap_or_else(|| PathBuf::from(arg));
        }
        if let Some(rest) = arg.strip_prefix("~/").or_else(|| arg.strip_prefix("~\\"))
            && let Some(home) = dirs::home_dir()
        {
            return home.join(rest);
        }
        PathBuf::from(arg)
    }

    /// The notification a session message calls for: a desktop toast and/or an
    /// audio file when a turn finished, failed, or blocked on the user, `None`
    /// for every other message and while both prefs are off.
    ///
    /// The two turn-end events notify, and so do the two prompts that stop the
    /// turn until the user answers — a permission ask and a question prompt.
    /// Those are exactly the moments a user who stepped away has to come back,
    /// and the status row alone cannot reach them. A retryable failure never
    /// does: the core reports `RetryScheduled` for those and reserves
    /// `StreamError` for retries it gave up on (or a wait the user cancelled).
    /// A compaction and its resume stay silent for the same reason — the turn
    /// carries on by itself.
    fn session_notice(&self, msg: &SessionMessage) -> Option<AppEffect> {
        if !self.notify.toast && !self.notify.sound {
            return None;
        }
        let (body, file, defaults) = match msg {
            SessionMessage::Chat(ChatMessage::StreamDone) => (
                self.finished_turn_body(),
                self.notify.sound_file.as_deref(),
                DEFAULT_NOTIFY_SOUNDS,
            ),
            SessionMessage::Chat(ChatMessage::StreamError { error }) => (
                format!("Shuvarie — agent error: {}", first_line(error)),
                self.notify.error_sound_file.as_deref(),
                DEFAULT_NOTIFY_ERROR_SOUNDS,
            ),
            // A prompt plays the completion sound: its prefs carry one
            // attention sound, and both events mean the turn is parked on the
            // user.
            SessionMessage::PermissionRequested { description, .. } => (
                waiting_body("permission", Some(description)),
                self.notify.sound_file.as_deref(),
                DEFAULT_NOTIFY_SOUNDS,
            ),
            SessionMessage::QuestionAsked { questions, .. } => (
                waiting_body("an answer", question_gist(questions)),
                self.notify.sound_file.as_deref(),
                DEFAULT_NOTIFY_SOUNDS,
            ),
            SessionMessage::PassphraseRequested { command, .. } => (
                waiting_body("a GPG passphrase", Some(command)),
                self.notify.sound_file.as_deref(),
                DEFAULT_NOTIFY_SOUNDS,
            ),
            _ => return None,
        };
        Some(AppEffect::Notify {
            body: self.notify.toast.then_some(body),
            sounds: if self.notify.sound {
                notify::candidates(file, defaults)
            } else {
                Vec::new()
            },
        })
    }

    /// The toast text for a completed turn: the app and the session, when the
    /// session has a usable title.
    fn finished_turn_body(&self) -> String {
        match self.session_title_line() {
            Some(title) => format!("Shuvarie — agent completed: {title}"),
            None => "Shuvarie".to_string(),
        }
    }

    /// Whether the render loop should terminate.
    pub fn quit_requested(&self) -> bool {
        self.quit
    }

    /// Execute the frame's media renders and deliver the escape payloads
    /// (kitty transmissions, placed sixel/iTerm2 graphics). Paint is pure:
    /// this runs between frames, where `&mut` is legitimately held, and
    /// fills every render entry the pane and viewer paint read. The queued
    /// payloads reach the terminal outside the cell diff — a megabyte
    /// payload inside a cell symbol gets wrap-sliced into text by the pane's
    /// paint — and a draw that delivered one is immediately followed by one
    /// empty-diff draw (the loop re-draws on `Ok(true)`), letting the
    /// terminal re-render its grid with the now-transmitted graphic in
    /// place.
    pub fn after_frame(
        &mut self,
        frame_area: Rect,
        term: &mut PlatformTerminal,
    ) -> io::Result<bool> {
        self.session.chat.ensure_media_renders();
        if self.media_view.is_open() {
            self.media_view.after_frame(frame_area);
        }
        let mut writes = self.session.chat.take_media_writes();
        writes.extend(self.media_view.take_media_writes());
        if writes.is_empty() {
            return Ok(false);
        }

        for write in writes {
            super::session::media::write_media_write(term, write)?;
        }
        term.flush()?;
        Ok(true)
    }

    /// Pushes the frame's area into whichever overlay owns a scrollable list.
    ///
    /// Resize events only arrive on SIGWINCH, so a popup opened before the
    /// first one — or since the last one — would otherwise keep a zero-height
    /// viewport: its list offsets would never accumulate, pinning the selected
    /// row to the bottom of the page for the whole scroll. The render loop
    /// hands over the area it just painted; the popups only recompute when the
    /// height actually changed, so this is cheap enough for every frame.
    pub fn set_viewport(&mut self, area: Rect) {
        match self.overlay {
            Overlay::CommandMenu => {
                if let Some(h) = command_menu_list_height(area) {
                    self.command_menu
                        .update(CommandMenuMessage::Resize { viewport_height: h });
                }
            }
            Overlay::ModelPicker => {
                let fullscreen = self.welcome.open;
                if let Some(h) = model_picker_list_height(area, fullscreen) {
                    self.model_picker
                        .update(ModelPickerMessage::Resize { viewport_height: h });
                }
            }
            Overlay::AddProvider => {
                let fullscreen = self.welcome.open;
                if let Some(form) = &mut self.add_provider_form
                    && let Some(h) = add_provider_list_height(area, form.stage, fullscreen)
                {
                    form.update(AddProviderMessage::Resize { viewport_height: h });
                }
            }
            Overlay::SessionPicker => {
                if let Some(h) = session_picker_list_height(area) {
                    self.session_picker
                        .update(SessionPickerMessage::Resize { viewport_height: h });
                }
            }
            Overlay::Attach => {
                if let Some(h) = attach_list_height(area) {
                    self.attach
                        .update(AttachMessage::Resize { viewport_height: h });
                }
            }
            Overlay::ManageAttachments => {
                if let Some(h) = manage_attachments_list_height(area) {
                    let len = self.session.pending_attachments().len();
                    self.manage_attachments
                        .update(ManageAttachmentsMessage::Resize { viewport_height: h }, len);
                }
            }
            Overlay::HistorySearch => {
                if let Some(h) = history_search_list_height(area) {
                    self.history_search
                        .update(HistorySearchMessage::Resize { viewport_height: h });
                }
            }
            Overlay::SyncFrom => {
                if let Some(h) = sync_from_list_height(area) {
                    self.sync_from
                        .update(SyncFromMessage::Resize { viewport_height: h });
                }
            }
            Overlay::Settings => {
                if let Some(h) = settings_list_height(area) {
                    self.settings_editor
                        .update(SettingsMessage::Resize { viewport_height: h });
                }
            }
            // The decision-provider dialog is a fixed-size form with no list,
            // so it needs no viewport recalculation; the rest paint no
            // `scroll_offset_for` list at all.
            Overlay::None
            | Overlay::Welcome
            | Overlay::AddDecisionProvider
            | Overlay::AttachDir
            | Overlay::ConfirmQuit
            | Overlay::ProviderScan
            | Overlay::TitleEdit
            | Overlay::Tree
            | Overlay::Scene
            | Overlay::Variant
            | Overlay::ThemePicker
            | Overlay::Codemode
            | Overlay::AssistedBy
            | Overlay::MediaViewer
            | Overlay::Screensaver
            | Overlay::Todos
            | Overlay::PeakTable => {}
        }
    }

    /// Delete every kitty image the chat pane and viewer transmitted — the
    /// shutdown hop empties the terminal's image cache.
    pub fn write_kitty_shutdown_deletes<W: io::Write>(
        &mut self,
        terminal: &mut W,
    ) -> io::Result<()> {
        let mut writes = self.session.chat.take_kitty_delete_writes();
        writes.extend(self.media_view.take_kitty_delete_writes());
        if writes.is_empty() {
            return Ok(());
        }
        for bytes in writes {
            terminal.write_all(&bytes)?;
        }
        terminal.flush()
    }

    /// Tab title shown by the terminal emulator: the active session title
    /// (first line only), or [`NEW_SESSION_TITLE`] until the session has one.
    /// Always prefixed with the app name.
    pub fn window_title(&self) -> String {
        let title = self.session_title_line().unwrap_or(NEW_SESSION_TITLE);
        format!("Shuvarie — {title}")
    }

    /// The active session's title, first line only, when it has one: the tab
    /// title and the turn-finished toast both name the session this way.
    fn session_title_line(&self) -> Option<&str> {
        self.session
            .session_title
            .as_deref()
            .and_then(|t| t.lines().next())
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }

    pub fn map_event(&self, ev: Event) -> Option<AppMessage> {
        match ev {
            Event::Terminal(term_ev) => match term_ev {
                TermEvent::WindowResized(size) => Some(AppMessage::Resized {
                    rows: size.rows,
                    cols: size.cols,
                }),
                TermEvent::Mouse(mouse) if self.overlay == Overlay::None => match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        Some(AppMessage::Session(SessionMessage::Mouse {
                            kind: MouseKind::Down,
                            column: mouse.column,
                            row: mouse.row,
                        }))
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        Some(AppMessage::Session(SessionMessage::Mouse {
                            kind: MouseKind::Drag,
                            column: mouse.column,
                            row: mouse.row,
                        }))
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        Some(AppMessage::Session(SessionMessage::Mouse {
                            kind: MouseKind::Up,
                            column: mouse.column,
                            row: mouse.row,
                        }))
                    }
                    MouseEventKind::ScrollUp => Some(AppMessage::Session(SessionMessage::Wheel {
                        up: true,
                        column: mouse.column,
                        row: mouse.row,
                    })),
                    MouseEventKind::ScrollDown => {
                        Some(AppMessage::Session(SessionMessage::Wheel {
                            up: false,
                            column: mouse.column,
                            row: mouse.row,
                        }))
                    }
                    // Plain motion with no button down: drives the chat
                    // scrollbar's hover reveal.
                    MouseEventKind::Moved => Some(AppMessage::Session(SessionMessage::Hover {
                        column: mouse.column,
                        row: mouse.row,
                    })),
                    _ => None,
                },
                // A scrollbar press is owned by the active chat even if an
                // overlay opens before the button is released: the release
                // must still end the repeat instead of being swallowed.
                TermEvent::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::Up(MouseButton::Left) => Some(AppMessage::Session(
                        SessionMessage::Chat(ChatMessage::ScrollbarCancel),
                    )),
                    // Keep the pointer known while an overlay is up, so the
                    // bar reflects where the mouse really is once it closes.
                    MouseEventKind::Moved => Some(AppMessage::Session(SessionMessage::Hover {
                        column: mouse.column,
                        row: mouse.row,
                    })),
                    _ => None,
                },
                TermEvent::Paste(text) => self.map_paste(&text),
                TermEvent::Key(key) => {
                    // Transient OAuth device-flow prompt: swallows one key
                    // press (o/Enter opens the browser, others dismiss),
                    // leaving the underlying overlay untouched.
                    if self.auth.open {
                        return self.auth.map_event(&key).map(AppMessage::Auth);
                    }

                    // Transient warning popup: swallows one key press and
                    // dismisses, leaving the underlying overlay untouched.
                    if self.warning.open {
                        return self.warning.map_event(&key).map(AppMessage::Warning);
                    }

                    // Onboarding spreads across three overlays, but the
                    // configured `quit` chord asks to quit from every one of
                    // its pages; the form and the picker do not map it
                    // themselves. A deeper overlay (the quit prompt) keeps its
                    // own confirmation handling.
                    if self.welcome.open
                        && matches!(
                            self.overlay,
                            Overlay::Welcome | Overlay::AddProvider | Overlay::ModelPicker
                        )
                        && self.keys.matches(KeyAction::Quit, &key)
                    {
                        return Some(AppMessage::Welcome(WelcomeMessage::RequestQuit));
                    }

                    // Overlay events
                    match self.overlay {
                        Overlay::CommandMenu => {
                            return self
                                .command_menu
                                .map_event(&key)
                                .map(AppMessage::CommandMenu);
                        }
                        Overlay::AddProvider => {
                            return self
                                .add_provider_form
                                .as_ref()
                                .and_then(|f| f.map_event(&key))
                                .map(AppMessage::AddProvider);
                        }
                        Overlay::AddDecisionProvider => {
                            return self
                                .add_decision_provider_form
                                .as_ref()
                                .and_then(|f| f.map_event(&key))
                                .map(AppMessage::AddDecisionProvider);
                        }
                        Overlay::ModelPicker => {
                            return self
                                .model_picker
                                .map_event(&key)
                                .map(AppMessage::ModelPicker);
                        }
                        Overlay::Welcome => {
                            return self.welcome.map_event(&key).map(AppMessage::Welcome);
                        }
                        Overlay::ConfirmQuit => {
                            return self.confirm_quit.map_event(&key).map(|m| match m {
                                ConfirmQuitMessage::Confirm => AppMessage::ConfirmQuit,
                                ConfirmQuitMessage::Cancel => AppMessage::CancelQuit,
                            });
                        }
                        Overlay::ProviderScan => {
                            return self
                                .provider_scan
                                .map_event(&key)
                                .map(AppMessage::ProviderScan);
                        }
                        Overlay::SyncFrom => {
                            return self.sync_from.map_event(&key).map(AppMessage::SyncFrom);
                        }
                        Overlay::SessionPicker => {
                            return self
                                .session_picker
                                .map_event(&key)
                                .map(AppMessage::SessionPicker);
                        }
                        Overlay::Tree => {
                            return self.tree_popup.map_event(&key).map(AppMessage::Tree);
                        }
                        Overlay::Scene => {
                            return self.scene_picker.map_event(&key).map(AppMessage::Scene);
                        }
                        Overlay::Variant => {
                            return self.variant_picker.map_event(&key).map(AppMessage::Variant);
                        }
                        Overlay::ThemePicker => {
                            return self.theme_picker.map_event(&key).map(AppMessage::Theme);
                        }
                        Overlay::Codemode => {
                            return self
                                .codemode_editor
                                .map_event(&key)
                                .map(AppMessage::Codemode);
                        }
                        Overlay::Settings => {
                            return self
                                .settings_editor
                                .map_event(&key)
                                .map(AppMessage::Settings);
                        }
                        Overlay::HistorySearch => {
                            return self
                                .history_search
                                .map_event(&key)
                                .map(AppMessage::HistorySearch);
                        }
                        Overlay::TitleEdit => {
                            return self.title_popup.map_event(&key).map(AppMessage::TitlePopup);
                        }
                        Overlay::AssistedBy => {
                            return self.assisted_by.map_event(&key).map(AppMessage::AssistedBy);
                        }
                        Overlay::MediaViewer => {
                            return self.media_view.map_event(&key).map(AppMessage::MediaViewer);
                        }
                        Overlay::Screensaver => {
                            return self
                                .screensaver
                                .map_event(&key)
                                .map(AppMessage::Screensaver);
                        }
                        Overlay::Todos => {
                            return self.todo_popup.map_event(&key).map(AppMessage::Todos);
                        }
                        Overlay::PeakTable => {
                            return self.peak_table.map_event(&key).map(AppMessage::PeakTable);
                        }
                        Overlay::Attach => {
                            return self.attach.map_event(&key).map(AppMessage::Attach);
                        }
                        Overlay::AttachDir => {
                            return self.attach_dir.map_event(&key).map(AppMessage::AttachDir);
                        }
                        Overlay::ManageAttachments => {
                            return self
                                .manage_attachments
                                .map_event(&key)
                                .map(AppMessage::ManageAttachments);
                        }
                        Overlay::None => {}
                    }

                    // App key event
                    // A `/btw` side-question tab is read-only: only the tab
                    // chords and quit stay app-level, and everything else
                    // drives its side panel (or the prompt above it, which the
                    // session screen routes first). The shared core is never
                    // asked to start a session, switch scene, or open a picker
                    // from a fork's tab.
                    if self.active_is_side_question() {
                        if key.kind == KeyEventKind::Press {
                            if self.keys.matches(KeyAction::Quit, &key) {
                                return Some(AppMessage::RequestQuit);
                            }
                            // Tabs: the configured `tab-<digit>` and
                            // `tab-prev`/`tab-next` chords work exactly as on
                            // a session tab.
                            if let Some(msg) = self.map_tab_key(&key) {
                                return Some(msg);
                            }
                        }
                        return self.session.map_event(&key).map(AppMessage::Session);
                    }
                    if key.kind == KeyEventKind::Press
                        && let Some(msg) = self.map_app_action(&key)
                    {
                        return Some(msg);
                    }

                    self.session.map_event(&key).map(AppMessage::Session)
                }
                // A theme report (mode 2031 notification) or an OSC 11
                // background color report: the terminal's color scheme changed
                // under the run. `update` decides whether it means a repaint.
                TermEvent::Csi(Csi::Mode(Mode::ReportTheme(mode))) => Some(
                    AppMessage::TerminalScheme(theme::SchemeReport::Mode(match mode {
                        ThemeMode::Dark => ThemeVariant::Dark,
                        ThemeMode::Light => ThemeVariant::Light,
                    })),
                ),
                TermEvent::Osc(Osc::ChangeDynamicColors(
                    DynamicColorNumber::TextBackgroundColor,
                    colors,
                )) => colors.iter().find_map(|color| match color {
                    ColorOrQuery::Color(rgb) => Some(AppMessage::TerminalScheme(
                        theme::SchemeReport::Background((rgb.red, rgb.green, rgb.blue)),
                    )),
                    ColorOrQuery::Query => None,
                }),
                _ => None,
            },
            Event::Core { tab, event } => self.map_core_event(tab, event),
        }
    }

    /// The app-level actions a key press triggers, in priority order.
    ///
    /// Contextual actions come first: `copy` wins over `clear-input`, which
    /// wins over `quit`, so the three may share a default chord (Ctrl+C)
    /// without one hiding the others.
    fn map_app_action(&self, key: &KeyEvent) -> Option<AppMessage> {
        let keys = &self.keys;
        if keys.matches(KeyAction::Copy, key)
            && (self.session.input.buffer.selection().is_some()
                || self.session.chat.has_selection())
        {
            return Some(AppMessage::Session(SessionMessage::CopySelection));
        }
        if keys.matches(KeyAction::ClearInput, key) && !self.session.input.is_empty() {
            return Some(AppMessage::Session(SessionMessage::Text(
                TextAreaMessage::Clear,
            )));
        }
        if keys.matches(KeyAction::Quit, key) {
            return Some(AppMessage::RequestQuit);
        }
        if keys.matches(KeyAction::Cut, key) {
            return Some(AppMessage::Session(SessionMessage::CutSelection));
        }
        if keys.matches(KeyAction::CommandMenu, key) {
            return Some(AppMessage::OpenCommandMenu);
        }
        if keys.matches(KeyAction::HistorySearch, key) {
            return Some(AppMessage::HistorySearch(HistorySearchMessage::Open));
        }
        if keys.matches(KeyAction::CycleVariant, key) {
            return Some(AppMessage::CycleModelVariant);
        }
        if keys.matches(KeyAction::ScenePrev, key) {
            return Some(AppMessage::CycleScene { forward: false });
        }
        if keys.matches(KeyAction::SceneNext, key) {
            return Some(AppMessage::CycleScene { forward: true });
        }
        self.map_tab_key(key)
    }

    /// The tab chords (`tab-prev`, `tab-next`, `tab-1`…`tab-9`) while more
    /// than one tab is open; with a single tab every chord stays the
    /// composer's.
    fn map_tab_key(&self, key: &KeyEvent) -> Option<AppMessage> {
        if self.tabs.len() <= 1 {
            return None;
        }
        if self.keys.matches(KeyAction::TabPrev, key) {
            return Some(AppMessage::CycleTab { forward: false });
        }
        if self.keys.matches(KeyAction::TabNext, key) {
            return Some(AppMessage::CycleTab { forward: true });
        }
        self.keys
            .tab_position(key)
            .map(|position| AppMessage::GotoTab { position })
    }

    /// A core event, tagged with the tab whose core sent it.
    ///
    /// Everything one core reports about its agent — its stream, its tools, its
    /// session row, its roster, its scene set — belongs to that tab, so it is
    /// wrapped and routed there even while another tab is on screen. The few
    /// events about the *user's* setup rather than a tab's agent stay app-wide
    /// (see [`core_event_is_global`]).
    fn map_core_event(&self, tab: TabId, event: CoreEvent) -> Option<AppMessage> {
        // A `/btw` fork's updates and asks arrive on its parent core's stream
        // but belong to the fork's own tab.
        let side = match &event {
            CoreEvent::SideQuestion { id, .. } => Some(*id),
            CoreEvent::PermissionRequested { side: Some(id), .. }
            | CoreEvent::PassphraseRequested { side: Some(id), .. } => Some(*id),
            _ => None,
        };
        let target = match side {
            Some(id) => self.side_question_tab(id)?,
            None => tab,
        };
        let scoped = target != tab || !core_event_is_global(&event);
        let msg = self.map_core_message(target, event)?;
        Some(if scoped {
            AppMessage::for_tab(target, msg)
        } else {
            msg
        })
    }

    /// The one-to-one mapping from a core event to the message it means. Tab
    /// identity is added around it by [`App::map_core_event`]; only the arms that
    /// read per-tab state need it here.
    fn map_core_message(&self, tab: TabId, core_ev: CoreEvent) -> Option<AppMessage> {
        match core_ev {
            CoreEvent::Pong => Some(AppMessage::CommandMenu(CommandMenuMessage::Close)),
            CoreEvent::ModelsLoaded {
                provider_name,
                models,
            } => Some(AppMessage::ModelsLoaded {
                provider_name,
                models,
            }),
            CoreEvent::ModelsError {
                provider_name,
                error,
            } => Some(AppMessage::ModelsError {
                provider_name,
                error,
            }),
            CoreEvent::ConfigSaved => Some(AppMessage::ConfigSaved),
            CoreEvent::ConfigError { error } => Some(AppMessage::ConfigError { error }),
            CoreEvent::SettingsLoaded { snapshot } => Some(AppMessage::SettingsLoaded { snapshot }),
            CoreEvent::RegistryLoaded {
                registry,
                providers,
            } => Some(AppMessage::RegistryLoaded {
                registry,
                providers,
            }),
            CoreEvent::RegistryError { registry, error } => {
                Some(AppMessage::RegistryError { registry, error })
            }
            CoreEvent::SessionStarted => Some(AppMessage::SceneChanged {
                name: self.tab_scene_default(tab),
            }),
            CoreEvent::SessionCreated { id, title, scene } => {
                Some(AppMessage::SessionCreated { id, title, scene })
            }
            CoreEvent::SessionTitleChanged { id, title } => {
                Some(AppMessage::SessionTitleChanged { id, title })
            }
            CoreEvent::TitleError { error } => {
                Some(AppMessage::Session(SessionMessage::ShowStatus {
                    status: format!("error: {error}"),
                }))
            }
            CoreEvent::SideQuestion { event, .. } => {
                Some(AppMessage::Session(SessionMessage::SideQuestion(event)))
            }
            CoreEvent::TokenReceived { content } => Some(AppMessage::Session(
                SessionMessage::Chat(ChatMessage::TokenReceived { content }),
            )),
            CoreEvent::ReasoningReceived { content } => Some(AppMessage::Session(
                SessionMessage::Chat(ChatMessage::ReasoningReceived { content }),
            )),
            CoreEvent::ContextLoaded { paths } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::ContextLoaded { paths },
            ))),
            CoreEvent::ToolStarted {
                name,
                args,
                parent,
                call_id,
                waiting,
            } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::ToolStarted {
                    name,
                    args,
                    parent,
                    call_id: Some(call_id),
                    waiting,
                },
            ))),
            CoreEvent::ToolRunning {
                name,
                parent,
                call_id,
            } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::ToolRunning {
                    name,
                    parent,
                    call_id: Some(call_id),
                },
            ))),
            CoreEvent::ToolFinished {
                name,
                ok,
                output,
                parent,
                file_change,
                streams,
                duration_ms,
                call_id,
            } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::ToolFinished {
                    name,
                    ok,
                    output,
                    parent,
                    file_change,
                    streams,
                    duration_ms,
                    call_id: Some(call_id),
                },
            ))),
            CoreEvent::ToolOutput {
                tool,
                parent,
                call_id,
                stdout,
                stderr,
            } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::ToolOutput {
                    tool,
                    parent,
                    call_id,
                    stdout,
                    stderr,
                },
            ))),
            CoreEvent::ToolFileChange {
                tool,
                parent,
                call_id,
                file_change,
            } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::ToolFileChange {
                    tool,
                    parent,
                    call_id: Some(call_id),
                    file_change,
                },
            ))),
            CoreEvent::ToolWaiting {
                tool,
                parent,
                call_id,
                waiting_for,
            } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::ToolWaiting {
                    tool,
                    parent,
                    call_id: Some(call_id),
                    waiting_for,
                },
            ))),
            CoreEvent::BashStarted { id, command } => Some(AppMessage::Session(
                SessionMessage::Bash(BashMessage::Started { id, command }),
            )),
            CoreEvent::BashOutput { id, stdout, stderr } => Some(AppMessage::Session(
                SessionMessage::Bash(BashMessage::Output { id, stdout, stderr }),
            )),
            CoreEvent::BashFinished {
                id,
                ok,
                exit,
                stdout,
                stderr,
                duration_ms,
            } => Some(AppMessage::Session(SessionMessage::Bash(
                BashMessage::Finished {
                    id,
                    ok,
                    exit,
                    stdout,
                    stderr,
                    duration_ms,
                },
            ))),
            CoreEvent::SubagentStarted {
                instruction,
                call_id,
                waiting,
            } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::SubagentStarted {
                    instruction,
                    call_id: Some(call_id),
                    waiting,
                },
            ))),
            CoreEvent::SubagentFinished {
                ok,
                output: _,
                duration_ms,
                call_id,
            } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::SubagentFinished {
                    ok,
                    duration_ms,
                    call_id: Some(call_id),
                },
            ))),
            CoreEvent::SubagentText { parent, text } => Some(AppMessage::Session(
                SessionMessage::Chat(ChatMessage::SubagentText { parent, text }),
            )),
            CoreEvent::SubagentReasoning { parent, text } => Some(AppMessage::Session(
                SessionMessage::Chat(ChatMessage::SubagentReasoning { parent, text }),
            )),
            CoreEvent::StreamDone { .. } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::StreamDone,
            ))),
            CoreEvent::TurnMeta { meta } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::TurnMeta { meta },
            ))),
            CoreEvent::PromptSteered { content } => Some(AppMessage::Session(
                SessionMessage::Chat(ChatMessage::SteeredQueued { content }),
            )),
            CoreEvent::TurnStarted {
                content,
                attachments,
                steered,
            } => Some(AppMessage::Session(SessionMessage::TurnStarted {
                content,
                attachments,
                steered,
            })),
            CoreEvent::AttachmentMedia { items } => Some(AppMessage::MediaArrived(
                items
                    .into_iter()
                    .map(|item| {
                        (
                            item.sha256,
                            item.bytes.map(|bytes| MediaBytes(bytes.into())),
                        )
                    })
                    .collect(),
            )),
            CoreEvent::AttachmentsProbed { token, items } => {
                Some(AppMessage::Session(SessionMessage::AttachmentsProbed {
                    token,
                    items,
                }))
            }
            CoreEvent::AttachmentCandidates {
                token,
                items,
                error,
            } => Some(AppMessage::Attach(AttachMessage::Candidates {
                token,
                items,
                error,
            })),
            CoreEvent::DirectoryCandidates { token, items } => {
                Some(AppMessage::AttachDir(DirPromptMessage::Hints {
                    token,
                    items,
                }))
            }
            CoreEvent::ClipboardImage { attachment } => {
                Some(AppMessage::Session(SessionMessage::ClipboardAttached {
                    path: attachment.path,
                    probe: attachment.probe,
                }))
            }
            CoreEvent::AttachmentNotice { text } => {
                Some(AppMessage::Session(SessionMessage::ShowStatus {
                    status: text,
                }))
            }
            CoreEvent::SteeredRecalled { stacked, content } => {
                Some(AppMessage::Session(SessionMessage::SteeredRecalled {
                    stacked,
                    content,
                }))
            }
            CoreEvent::SteeredCleared => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::SteeredCleared,
            ))),
            CoreEvent::StreamError { error } => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::StreamError { error },
            ))),
            CoreEvent::StreamCancelled => Some(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::StreamCancelled,
            ))),
            CoreEvent::CompactionStarted => {
                Some(AppMessage::Session(SessionMessage::CompactionStarted))
            }
            CoreEvent::CompactionFinished => {
                Some(AppMessage::Session(SessionMessage::CompactionFinished))
            }
            CoreEvent::CompactionNotice { text } => {
                Some(AppMessage::Session(SessionMessage::CompactionNotice {
                    text,
                }))
            }
            CoreEvent::RetryScheduled {
                reason,
                message,
                attempt,
                max_attempts,
                delay_ms,
            } => Some(AppMessage::Session(SessionMessage::RetryScheduled {
                reason,
                message,
                attempt,
                max_attempts,
                delay_ms,
            })),
            CoreEvent::UsageUpdate {
                usage,
                cost,
                context_tokens,
            } => Some(AppMessage::Session(SessionMessage::UsageUpdate {
                usage,
                cost,
                context_tokens,
            })),
            CoreEvent::UsageSnapshot { usage, cost } => {
                Some(AppMessage::Session(SessionMessage::UsageSnapshot {
                    usage,
                    cost,
                }))
            }
            CoreEvent::SessionsLoaded { sessions } => Some(AppMessage::SessionsLoaded { sessions }),
            CoreEvent::SessionLoaded { id, title, session } => {
                Some(AppMessage::SessionLoaded { id, title, session })
            }
            CoreEvent::SessionDeleted { id } => Some(AppMessage::SessionDeleted { id }),
            CoreEvent::SessionLocked { .. } => Some(AppMessage::SessionLocked),
            CoreEvent::SessionError { error } => Some(AppMessage::SessionError { error }),
            CoreEvent::Forked { session, prompt } => {
                Some(AppMessage::Session(SessionMessage::Forked {
                    session,
                    prompt,
                }))
            }
            CoreEvent::SessionCompacted { session } => {
                Some(AppMessage::Session(SessionMessage::SessionCompacted {
                    session,
                }))
            }
            CoreEvent::ModelUsed { session_id, models } => {
                Some(AppMessage::Session(SessionMessage::ModelsUsed {
                    session_id,
                    models,
                }))
            }
            CoreEvent::SessionTree { session } => Some(AppMessage::SessionTree { session }),
            CoreEvent::SessionExported { path } => {
                Some(AppMessage::Session(SessionMessage::ShowStatus {
                    status: format!("Exported to {}", path.display()),
                }))
            }
            CoreEvent::SearchResults { hits } => {
                Some(AppMessage::HistorySearch(HistorySearchMessage::Results {
                    hits,
                }))
            }
            CoreEvent::SearchError { error } => {
                Some(AppMessage::HistorySearch(HistorySearchMessage::Error {
                    error,
                }))
            }
            CoreEvent::QuestionAsked { id, questions } => {
                Some(AppMessage::Session(SessionMessage::QuestionAsked {
                    id,
                    questions,
                }))
            }
            CoreEvent::PermissionRequested {
                id,
                side: _,
                description,
                allow_session,
                allow_dir,
            } => Some(AppMessage::Session(SessionMessage::PermissionRequested {
                id,
                description,
                allow_session,
                allow_dir,
            })),
            CoreEvent::PassphraseRequested {
                id,
                side: _,
                prompt,
                command,
                attempt,
                max_attempts,
            } => Some(AppMessage::Session(SessionMessage::PassphraseRequested {
                id,
                prompt,
                command,
                attempt,
                max_attempts,
            })),
            CoreEvent::LspStatus { servers } => Some(AppMessage::LspStatus { servers }),
            CoreEvent::LspDiagnostics { path, diagnostics } => {
                Some(AppMessage::LspDiagnostics { path, diagnostics })
            }
            CoreEvent::LspError { error } => Some(AppMessage::LspError { error }),
            CoreEvent::McpStatus { servers } => Some(AppMessage::McpStatus { servers }),
            CoreEvent::McpError { error } => Some(AppMessage::McpError { error }),
            CoreEvent::SkillsLoaded { skills, warnings } => {
                Some(AppMessage::SkillsLoaded { skills, warnings })
            }
            CoreEvent::CustomCommandsLoaded { commands, warnings } => {
                Some(AppMessage::CustomCommandsLoaded { commands, warnings })
            }
            CoreEvent::ScenesLoaded {
                scenes,
                default,
                warnings,
            } => Some(AppMessage::ScenesLoaded {
                scenes,
                default,
                warnings,
            }),
            CoreEvent::SceneChanged { name } => Some(AppMessage::SceneChanged { name }),
            CoreEvent::SceneError { error } => {
                Some(AppMessage::Session(SessionMessage::ShowError { error }))
            }
            CoreEvent::ShellWarning { message } => Some(AppMessage::ShellWarning { message }),
            CoreEvent::AuthPrompt {
                provider,
                verification_uri,
                user_code,
            } => Some(AppMessage::Auth(AuthMessage::Prompt {
                provider,
                verification_uri,
                user_code,
            })),
            CoreEvent::AuthSuccess { provider } => {
                Some(AppMessage::Auth(AuthMessage::Succeeded { provider }))
            }
            CoreEvent::AuthFailed { provider, error } => {
                Some(AppMessage::Auth(AuthMessage::Failed { provider, error }))
            }
        }
    }

    /// Bracketed-paste payload routing. Text-entry surfaces accept the paste;
    /// navigation-only overlays and the transient popups drop it.
    fn map_paste(&self, text: &str) -> Option<AppMessage> {
        if self.auth.open || self.warning.open {
            return None;
        }
        match self.overlay {
            Overlay::None => self.session.map_paste(text).map(AppMessage::Session),
            Overlay::HistorySearch => Some(AppMessage::HistorySearch(HistorySearchMessage::Paste(
                text.to_string(),
            ))),
            // The finder's query is text: a paste edits it.
            Overlay::Attach => Some(AppMessage::Attach(AttachMessage::Paste(text.to_string()))),
            Overlay::AttachDir => Some(AppMessage::AttachDir(DirPromptMessage::Paste(
                text.to_string(),
            ))),
            Overlay::AddProvider => self
                .add_provider_form
                .as_ref()
                .map(|_| AppMessage::AddProvider(AddProviderMessage::Paste(text.to_string()))),
            Overlay::AddDecisionProvider => self.add_decision_provider_form.as_ref().map(|_| {
                AppMessage::AddDecisionProvider(AddDecisionProviderMessage::Paste(text.to_string()))
            }),
            // Every search row is a text-entry surface: a paste edits its
            // query as one edit instead of being dropped.
            Overlay::CommandMenu => Some(AppMessage::CommandMenu(CommandMenuMessage::Search(
                SearchMessage::Paste(text.to_string()),
            ))),
            Overlay::SessionPicker => Some(AppMessage::SessionPicker(
                SessionPickerMessage::Search(SearchMessage::Paste(text.to_string())),
            )),
            Overlay::ModelPicker => Some(AppMessage::ModelPicker(ModelPickerMessage::Search(
                SearchMessage::Paste(text.to_string()),
            ))),
            Overlay::Welcome
            | Overlay::ConfirmQuit
            | Overlay::ProviderScan
            | Overlay::SyncFrom
            | Overlay::Tree
            | Overlay::Scene
            | Overlay::Variant
            | Overlay::ThemePicker
            | Overlay::Codemode
            | Overlay::Settings
            | Overlay::AssistedBy
            | Overlay::MediaViewer
            | Overlay::Screensaver
            | Overlay::Todos
            | Overlay::PeakTable
            | Overlay::ManageAttachments => None,
            Overlay::TitleEdit => Some(AppMessage::TitlePopup(TitleMessage::Paste(
                text.to_string(),
            ))),
        }
    }

    pub fn update(&mut self, msg: AppMessage) -> Option<AppEffect> {
        match msg {
            // A message about a specific tab: routed there before anything else
            // looks at it (see `apply_to_tab`).
            AppMessage::Tab { tab, msg } => return self.apply_to_tab(tab, *msg),
            AppMessage::OpenCommandMenu => {
                self.session.update(SessionMessage::ClearError);
                self.update_command_availability();
                self.command_menu.open();
                self.overlay = Overlay::CommandMenu;
            }
            AppMessage::CycleModelVariant => {
                self.send_all(shuvarie_core::Command::CycleVariant);
            }
            AppMessage::CycleTab { forward } => {
                // A single tab has nowhere to cycle to, and the keys stay free
                // for the composer in that case.
                if self.tabs.len() > 1 {
                    let current = self.active_index();
                    let len = self.tabs.len();
                    let next = if forward {
                        (current + 1) % len
                    } else {
                        (current + len - 1) % len
                    };
                    self.switch_to_position(next);
                }
            }
            AppMessage::GotoTab { position } => self.switch_to_position(position),
            AppMessage::CycleScene { forward } => self.cycle_scene(forward),
            AppMessage::TabOpened { root, cmd_tx } => {
                let id = self.open_tab(root, cmd_tx);
                self.opened_tab = Some(id);
                // Leaving the current tab: its scroll has to be persisted before
                // its screen is parked.
                self.save_scroll();
                self.set_active(id);
            }
            AppMessage::TabOpenFailed { root, error } => {
                self.session.update(SessionMessage::ShowError {
                    error: format!("cannot open a tab in {}: {error}", root.display()),
                });
            }
            AppMessage::TabClosed { id } => self.close_tab(id),
            AppMessage::RequestQuit => {
                self.open_confirm_quit();
            }
            AppMessage::ConfirmQuit => {
                if let Some(ConfirmQuitEffect::Confirm) =
                    self.confirm_quit.update(ConfirmQuitMessage::Confirm)
                {
                    return Some(self.quit_now());
                }
            }
            AppMessage::CancelQuit => {
                self.confirm_quit.update(ConfirmQuitMessage::Cancel);
                // The quit prompt can also open over onboarding or the
                // `/screensaver` scene, so canceling must return to the page it
                // covered rather than the bare session. Both of those outlive
                // the prompt, so the overlay has to be pointed back at them —
                // the scene would otherwise stay up while keys went to the
                // session underneath it.
                self.overlay = if self.welcome.open {
                    welcome_overlay(self.welcome.stage)
                } else if self.screensaver.is_open() {
                    Overlay::Screensaver
                } else {
                    Overlay::None
                };
            }
            AppMessage::ProviderScan(m) => {
                if let Some(effect) = self.provider_scan.update(m) {
                    match effect {
                        ProviderScanEffect::Confirm { detected } => {
                            self.register_detected_providers(detected)
                        }
                        // The provider dialog can open this offer, and it keeps
                        // the page it was opened from when the offer is declined.
                        ProviderScanEffect::Cancel if self.add_provider_form.is_some() => {
                            self.overlay = Overlay::AddProvider;
                        }
                        ProviderScanEffect::Cancel => self.close_overlay(),
                    }
                }
            }
            AppMessage::SyncFrom(m) => {
                if let Some(effect) = self.sync_from.update(m) {
                    match effect {
                        SyncFromEffect::Sync { registry, source } => {
                            // The pick lands back in the selector that opened
                            // the picker: its registry manager owns the states.
                            self.leave_sync_from();
                            match self.overlay {
                                Overlay::AddProvider => {
                                    if let Some(form) = &mut self.add_provider_form
                                        && let AddProviderOutcome::SyncRegistries(syncs) = form
                                            .update(AddProviderMessage::SyncFrom {
                                                registry,
                                                source,
                                            })
                                    {
                                        self.sync_registries(syncs);
                                    }
                                }
                                Overlay::ModelPicker => {
                                    if let Some(ModelPickerEffect::SyncRegistries(syncs)) = self
                                        .model_picker
                                        .update(ModelPickerMessage::SyncFrom { registry, source })
                                    {
                                        self.sync_registries(syncs);
                                    }
                                }
                                _ => {}
                            }
                        }
                        SyncFromEffect::Close => self.leave_sync_from(),
                    }
                }
            }
            AppMessage::Session(m) => {
                // Detected before the session applies it: the notice only reads
                // the session title (which no session message mutates) and the
                // message's own prompt text.
                if let Some(effect) = self.session_notice(&m) {
                    self.pending_effects.push(effect);
                }
                let effect = self.session.update(m);
                if self.tree_popup.open {
                    self.tree_popup.set_busy(self.session.is_busy());
                }
                // The message's own effect first (it may hop an app-effect —
                // a clipboard write or a builtin command); the compose-side
                // sync's queued core requests (attachment probe, attachment
                // finder ranking) drain after — a session update on the very
                // next message flushes any that collide with an app hop.
                if let Some(app_effect) =
                    effect.and_then(|effect| self.handle_session_effect(effect))
                {
                    return Some(app_effect);
                }
                for deferred in self.session.take_deferred_effects() {
                    if let Some(app_effect) = self.handle_session_effect(deferred) {
                        return Some(app_effect);
                    }
                }
                return None;
            }
            AppMessage::MediaArrived(items) => {
                // Feed an open viewer from the same content channel the chat
                // pane consumes, then delegate to the session hop.
                if self.media_view.is_open() {
                    self.media_view.receive(&items);
                    let missing = self.media_view.missing();
                    if !missing.is_empty() {
                        self.ctx
                            .send(shuvarie_core::Command::LoadAttachmentMedia { hashes: missing });
                    }
                }
                return self.update(AppMessage::Session(SessionMessage::Chat(
                    ChatMessage::MediaArrived { items },
                )));
            }
            AppMessage::MediaViewer(m) => {
                self.media_view.update(m);
                if self.media_view.is_open() {
                    let missing = self.media_view.missing();
                    if !missing.is_empty() {
                        self.ctx
                            .send(shuvarie_core::Command::LoadAttachmentMedia { hashes: missing });
                    }
                } else if self.overlay == Overlay::MediaViewer {
                    self.overlay = Overlay::None;
                }
            }
            AppMessage::Screensaver(m) => {
                let effect = self.screensaver.update(m);
                if self.overlay == Overlay::Screensaver && !self.screensaver.is_open() {
                    self.overlay = Overlay::None;
                }
                if let Some(ScreensaverEffect::RequestQuit) = effect {
                    self.open_confirm_quit();
                }
            }
            AppMessage::SessionTree { session } => {
                // An answer to an interactive command (`/tree`), which only the
                // tab on screen can have issued: a background tab's would open
                // the popup over a session it does not describe.
                if self.foreground() {
                    if self.tree_popup.open {
                        self.tree_popup.set_rows(&session);
                    } else {
                        self.tree_popup.open(&session);
                        self.overlay = Overlay::Tree;
                    }
                    self.tree_popup.set_busy(self.session.is_busy());
                }
            }
            AppMessage::Scene(m) => {
                if let Some(effect) = self.scene_picker.update(m) {
                    match effect {
                        scene::SceneEffect::Switch { name } => {
                            self.close_overlay();
                            self.request_scene(name);
                        }
                        scene::SceneEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::Variant(m) => {
                if let Some(effect) = self.variant_picker.update(m) {
                    match effect {
                        variant::VariantEffect::Set { variant } => {
                            self.close_overlay();
                            self.send_all(shuvarie_core::Command::SelectVariant { variant });
                        }
                        variant::VariantEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::Theme(m) => {
                if let Some(effect) = self.theme_picker.update(m) {
                    match effect {
                        ThemePickerEffect::Preview { colors } => {
                            // Live preview while walking: repaint with the
                            // highlighted palette immediately.
                            theme::set(colors);
                            self.session.update(SessionMessage::ThemeChanged);
                        }
                        ThemePickerEffect::Select { pref } => {
                            // Keep the previewed palette; record the choice
                            // in the config file.
                            self.theme_backup = None;
                            self.current_theme_pref = pref.clone();
                            self.close_overlay();
                            self.send_all(shuvarie_core::Command::SetUiTheme { pref });
                        }
                        ThemePickerEffect::Close => {
                            // Walked away without picking: repaint with the
                            // palette active at open.
                            if let Some(colors) = self.theme_backup.take() {
                                theme::set(colors);
                                self.session.update(SessionMessage::ThemeChanged);
                            }
                            self.close_overlay();
                        }
                    }
                }
            }
            AppMessage::Codemode(m) => {
                if let Some(effect) = self.codemode_editor.update(m) {
                    match effect {
                        CodemodeEffect::Changed(prefs) => {
                            // The core owns the config file: it applies the
                            // three switches and persists them, and reports
                            // back through `ConfigSaved`.
                            self.codemode_prefs = prefs;
                            self.ctx.send(shuvarie_core::Command::SetCodemode {
                                enabled: prefs.enabled,
                                mode: prefs.mode,
                                store: prefs.store,
                            });
                        }
                        CodemodeEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::Settings(m) => {
                if let Some(effect) = self.settings_editor.update(m) {
                    match effect {
                        SettingsEffect::Save { scope, edits } => {
                            self.settings_saving = true;
                            self.ctx
                                .send(shuvarie_core::Command::ApplySettings { scope, edits });
                        }
                        SettingsEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::SessionPicker(m) => {
                if let Some(effect) = self.session_picker.update(m) {
                    match effect {
                        SessionPickerEffect::LoadSession { id } => {
                            self.save_scroll();
                            self.ctx.send(shuvarie_core::Command::LoadSession { id });
                            self.close_overlay();
                        }
                        SessionPickerEffect::DeleteSession { id } => {
                            self.ctx.send(shuvarie_core::Command::DeleteSession { id });
                        }
                        SessionPickerEffect::NewSession => {
                            self.save_scroll();
                            self.session.update(SessionMessage::Reset);
                            self.ctx.send(shuvarie_core::Command::NewSession);
                            self.close_overlay();
                        }
                        SessionPickerEffect::Close => {
                            self.close_overlay();
                        }
                    }
                }
            }
            AppMessage::Tree(m) => {
                if let Some(effect) = self.tree_popup.update(m) {
                    match effect {
                        TreeEffect::Fork {
                            node,
                            summarize,
                            after,
                        } => {
                            self.close_overlay();
                            self.ctx.send(shuvarie_core::Command::ForkSession {
                                node: Some(node),
                                summarize,
                                after,
                            });
                        }
                        TreeEffect::DeleteBranch { node } => {
                            self.ctx.send(shuvarie_core::Command::DeleteBranch { node });
                        }
                        TreeEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::TitlePopup(m) => {
                if let Some(effect) = self.title_popup.update(m) {
                    match effect {
                        TitleEffect::Set { title } => {
                            self.close_overlay();
                            self.ctx.send(shuvarie_core::Command::SetTitle { title });
                        }
                        TitleEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::AssistedBy(m) => {
                if let Some(effect) = self.assisted_by.update(m) {
                    match effect {
                        AssistedByEffect::Copy { content } => {
                            return Some(AppEffect::CopyToClipboard(content));
                        }
                        AssistedByEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::Todos(m) => {
                if let Some(effect) = self.todo_popup.update(m) {
                    match effect {
                        TodoEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::PeakTable(m) => {
                if let Some(effect) = self.peak_table.update(m) {
                    match effect {
                        PeakTableEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::Attach(m) => {
                let effect = self.attach.update(m);
                match effect {
                    Some(AttachEffect::Accept(path)) => {
                        // The pick lands in the composer's strip; its probe is
                        // queued there and drained right away, since this hop
                        // bypasses `SessionMessage`.
                        self.session.attach_picked(path);
                        self.close_attach_finder();
                        if let Some(app_effect) = self.drain_session_effects() {
                            return Some(app_effect);
                        }
                    }
                    Some(AttachEffect::EditDir) => self.open_attach_dir_prompt(),
                    Some(AttachEffect::Close) => self.close_attach_finder(),
                    None => {}
                }
                // Every edit may need the core to re-rank the index.
                self.request_attach_candidates();
            }
            AppMessage::ManageAttachments(m) => {
                // The strip lives on the session, so the dialog reads its length
                // per message instead of caching a copy that could go stale.
                let len = self.session.pending_attachments().len();
                if let Some(effect) = self.manage_attachments.update(m, len) {
                    match effect {
                        ManageAttachmentsEffect::Add => self.open_attach_finder(None),
                        ManageAttachmentsEffect::Remove(index) => {
                            self.session.remove_attachment(index);
                            if let Some(app_effect) = self.drain_session_effects() {
                                return Some(app_effect);
                            }
                        }
                        ManageAttachmentsEffect::Move { from, to } => {
                            self.session.move_attachment(from, to);
                            if let Some(app_effect) = self.drain_session_effects() {
                                return Some(app_effect);
                            }
                        }
                        ManageAttachmentsEffect::Close => self.close_overlay(),
                    }
                }
            }
            AppMessage::AttachDir(m) => {
                if let Some(effect) = self.attach_dir.update(m) {
                    match effect {
                        DirPromptEffect::Submit { dir, hint } => {
                            self.set_attach_root(&dir, hint.as_deref())
                        }
                        DirPromptEffect::Close => {
                            // Back to the picker it was opened from.
                            self.attach_dir.close();
                            if self.attach.open {
                                self.overlay = Overlay::Attach;
                            } else {
                                self.close_overlay();
                            }
                        }
                    }
                }
                // Every edit may need the core to re-list the typed directory.
                self.request_attach_dir_hints();
            }
            AppMessage::AddProvider(m) => {
                if let Some(form) = &mut self.add_provider_form {
                    let outcome = form.update(m);
                    match outcome {
                        AddProviderOutcome::Cancel if self.welcome.open => {
                            // Escaping the form's first page walks back to the
                            // title rather than stranding the user in a session
                            // with no provider behind it.
                            self.back_to_intro();
                        }
                        AddProviderOutcome::Cancel => {
                            self.close_overlay();
                        }
                        AddProviderOutcome::OpenSync(sources) => self.open_sync_from(sources),
                        AddProviderOutcome::SyncRegistries(syncs) => self.sync_registries(syncs),
                        AddProviderOutcome::ScanEnv => {
                            // The form stays up under the offer, so declining it
                            // lands back on the list the scan was picked from.
                            let detected = shuvarie_core::provider_env::scan(&self.ctx.connections);
                            self.open_provider_scan(detected);
                        }
                        AddProviderOutcome::Submit {
                            kind,
                            catalog,
                            name,
                            api_key,
                            api_key_env,
                            base_url,
                        } => {
                            let id = uuid::Uuid::now_v7().to_string();
                            let pc = shuvarie_core::ProviderConfig::new(
                                name.clone(),
                                kind,
                                api_key,
                                base_url,
                            )
                            .with_catalog(catalog)
                            .with_api_key_env(api_key_env);
                            // OAuth2 device-flow providers sign in right
                            // away, so the verification URL + user code
                            // surface immediately.
                            let oauth_login = shuvarie_core::catalog::oauth_device_login(&pc);
                            self.pending_model_pick = Some(id.clone());
                            self.send_all(shuvarie_core::Command::AddProvider {
                                id: id.clone(),
                                config: pc,
                            });
                            self.send_all(shuvarie_core::Command::SetActiveProvider {
                                name: id.clone(),
                            });
                            self.ctx.send(shuvarie_core::Command::ListModels {
                                provider_name: id.clone(),
                            });
                            if oauth_login {
                                self.ctx
                                    .send(shuvarie_core::Command::AuthProviderLogin { name: id });
                            }
                            // The form stays up: `ModelsLoaded` pages on to the
                            // picker, or straight to the closing page when the
                            // provider lists no models at all.
                        }
                        AddProviderOutcome::None => {}
                    }
                }
            }
            AppMessage::AddDecisionProvider(m) => {
                if let Some(form) = &mut self.add_decision_provider_form {
                    match form.update(m) {
                        AddDecisionProviderOutcome::Cancel => self.close_overlay(),
                        AddDecisionProviderOutcome::Submit {
                            name,
                            base_url,
                            api_key,
                            model,
                        } => {
                            // The connection and the active selection are
                            // written together: a decision connection is
                            // unusable without a model, so a half-saved
                            // selection would leave the shell checks with
                            // nothing to ask.
                            self.send_all(shuvarie_core::Command::SetDecisionProvider {
                                name,
                                api_key,
                                base_url: Some(base_url),
                                model,
                            });
                            self.close_overlay();
                        }
                        AddDecisionProviderOutcome::None => {}
                    }
                }
            }
            AppMessage::ModelPicker(m) => {
                if let Some(effect) = self.model_picker.update(m) {
                    match effect {
                        ModelPickerEffect::Selected { provider, model } => {
                            if let Some(provider) = provider
                                && self
                                    .ctx
                                    .connections
                                    .active
                                    .as_ref()
                                    .map(|a| a.provider.as_str())
                                    != Some(provider.as_str())
                            {
                                self.send_all(shuvarie_core::Command::SetActiveProvider {
                                    name: provider,
                                });
                            }
                            self.send_all(shuvarie_core::Command::SetActiveModel { model });
                            self.leave_model_picker();
                        }
                        ModelPickerEffect::OpenSync(sources) => self.open_sync_from(sources),
                        ModelPickerEffect::SyncRegistries(syncs) => {
                            // Syncing keeps the picker up: the result fills the
                            // rows it was asked for.
                            self.sync_registries(syncs)
                        }
                        ModelPickerEffect::Close => {
                            if self
                                .ctx
                                .connections
                                .active
                                .as_ref()
                                .is_none_or(|a| a.model.is_none())
                                && let Some(first) = self.model_picker.active_default_model()
                            {
                                self.send_all(shuvarie_core::Command::SetActiveModel {
                                    model: first,
                                });
                            }
                            self.leave_model_picker();
                        }
                    }
                }
            }
            AppMessage::CommandMenu(m) => {
                if let Some(action) = self.command_menu.update(m) {
                    match action {
                        CommandRef::Builtin(action) => {
                            if let Some(effect) = self.run_command(action, None) {
                                return Some(effect);
                            }
                        }
                        CommandRef::Custom { name, .. } => {
                            // The session owns the command roster and the
                            // expansion.
                            self.session
                                .update(SessionMessage::RunCustomCommand { name });
                        }
                    }
                }
                if !self.command_menu.open && self.overlay == Overlay::CommandMenu {
                    self.overlay = Overlay::None;
                }
            }
            AppMessage::HistorySearch(m) => {
                // Search runs against one store, so its answers belong to the tab
                // that asked; a background tab's are dropped like the picker's.
                if !self.foreground()
                    && matches!(
                        m,
                        HistorySearchMessage::Results { .. } | HistorySearchMessage::Error { .. }
                    )
                {
                    return None;
                }
                if let Some(effect) = self.history_search.update(m) {
                    match effect {
                        HistorySearchEffect::Open => {
                            self.overlay = Overlay::HistorySearch;
                        }
                        HistorySearchEffect::Search { query } => {
                            self.ctx
                                .send(shuvarie_core::Command::SearchHistory { query });
                        }
                        HistorySearchEffect::LoadSession { id } => {
                            self.save_scroll();
                            self.ctx.send(shuvarie_core::Command::LoadSession { id });
                            self.close_overlay();
                        }
                        HistorySearchEffect::Close => {
                            self.close_overlay();
                        }
                    }
                }
            }
            AppMessage::Welcome(m) => {
                if let Some(effect) = self.welcome.update(m) {
                    match effect {
                        WelcomeEffect::AddProvider => self.open_add_provider(),
                        // Closing every dialog drops the form and the picker
                        // with the flow; `welcome` has already closed itself.
                        WelcomeEffect::Finish => self.close_overlay(),
                        WelcomeEffect::RequestQuit => self.open_confirm_quit(),
                    }
                }
            }
            AppMessage::Resized { rows, cols } => {
                self.viewport_cols = cols;
                self.session
                    .sidebar
                    .update(SidebarMessage::SetWidth { cols });
                self.set_viewport(Rect::new(0, 0, cols, rows));
            }
            AppMessage::TerminalScheme(report) => {
                if let Some(variant) = theme::record_scheme(report) {
                    self.apply_terminal_mode(variant);
                }
                if matches!(report, theme::SchemeReport::Mode(_)) {
                    // A mode report names only dark or light; ask for the
                    // exact background so the session cover follows the tone.
                    return Some(AppEffect::QueryBackground);
                }
            }
            AppMessage::ConfigSaved => {
                self.reload_config();
            }
            AppMessage::ConfigError { error } => {
                if self.settings_editor.open {
                    self.settings_saving = false;
                    self.settings_editor.set_error(error);
                } else if let Some(form) = &mut self.add_provider_form {
                    form.error = Some(error);
                }
            }
            AppMessage::SettingsLoaded { snapshot } => {
                let snapshot = *snapshot;
                let saved = self.settings_saving;
                self.settings_saving = false;
                self.apply_ui_prefs(&snapshot.effective.ui);
                self.apply_keys(&snapshot.effective.keys);
                self.codemode_prefs = CodemodePrefs::from_config(&snapshot.effective.codemode);
                self.settings_editor.accept_snapshot(snapshot, saved);
                if saved {
                    // The other tabs' cores read per-turn settings from their
                    // own config copy: tell them the file changed.
                    self.send_all(shuvarie_core::Command::ReloadConfig);
                }
            }
            AppMessage::RegistryLoaded {
                registry,
                providers,
            } => match self.registry_route() {
                Overlay::AddProvider => {
                    if let Some(form) = &mut self.add_provider_form {
                        form.update(AddProviderMessage::RegistryLoaded {
                            registry,
                            providers,
                        });
                    }
                }
                Overlay::ModelPicker => {
                    self.model_picker
                        .update(ModelPickerMessage::RegistryLoaded {
                            registry,
                            providers,
                        });
                }
                _ => {}
            },
            AppMessage::RegistryError { registry, error } => match self.registry_route() {
                Overlay::AddProvider => {
                    if let Some(form) = &mut self.add_provider_form {
                        form.update(AddProviderMessage::RegistryError {
                            registry,
                            error: error.clone(),
                        });
                    }
                }
                Overlay::ModelPicker => {
                    self.model_picker
                        .update(ModelPickerMessage::RegistryError { registry, error });
                }
                // A sync that landed after its selector closed has no popup to
                // report to: the status row carries it, and the registry keeps
                // serving the copy its local save holds.
                _ => {
                    self.session.update(SessionMessage::ShowStatus {
                        status: format!("registry `{registry}`: {error}"),
                    });
                }
            },
            AppMessage::ModelsLoaded {
                provider_name,
                models,
            } => {
                if self.pending_model_pick.as_deref() == Some(provider_name.as_str()) {
                    self.pending_model_pick = None;
                    if models.is_empty() {
                        // Nothing to choose: the provider is configured, so
                        // onboarding is done with it.
                        if self.welcome.open {
                            self.enter_all_set();
                        } else {
                            self.session.update(SessionMessage::ShowError {
                                error: format!("{provider_name}: no models found"),
                            });
                        }
                    } else {
                        self.models.insert(provider_name.clone(), models.clone());
                        self.open_model_picker();
                    }
                    return None;
                }
                let empty = models.is_empty();
                self.models.insert(provider_name.clone(), models);
                if self.model_picker.open {
                    self.model_picker
                        .update(ModelPickerMessage::ProviderModels {
                            provider_name: provider_name.clone(),
                            models: self.models.get(&provider_name).cloned().unwrap_or_default(),
                        });
                }
                if empty {
                    return None;
                }
                if Some(provider_name.as_str())
                    == self
                        .ctx
                        .connections
                        .active
                        .as_ref()
                        .map(|a| a.provider.as_str())
                {
                    let models = self.models.get(&provider_name).unwrap();
                    let current = self
                        .ctx
                        .connections
                        .active
                        .as_ref()
                        .and_then(|a| a.model.as_deref());
                    let chosen = current
                        .filter(|c| models.iter().any(|m| m.id == *c))
                        .map(|c| c.to_string())
                        .or_else(|| models.first().map(|m| m.id.clone()));
                    if let Some(model) = chosen
                        && self
                            .ctx
                            .connections
                            .active
                            .as_ref()
                            .and_then(|a| a.model.as_deref())
                            != Some(model.as_str())
                    {
                        self.send_all(shuvarie_core::Command::SetActiveModel { model });
                    } else {
                        self.session.update(SessionMessage::UpdateConfig {
                            provider: self.provider_display_name(&provider_name),
                            model: current.map(|m| m.to_string()),
                            model_display: self.active_model_display(),
                            variant: self
                                .ctx
                                .connections
                                .active
                                .as_ref()
                                .and_then(|a| a.variant.clone()),
                            context_length: self.active_context_length(),
                            peaks: self.active_peaks(),
                        });
                    }
                }
            }
            AppMessage::ModelsError {
                provider_name,
                error,
            } => {
                if self.pending_model_pick.as_deref() == Some(provider_name.as_str()) {
                    self.pending_model_pick = None;
                    if self.welcome.open {
                        // Back to the form so the key or endpoint can be
                        // corrected and resubmitted.
                        self.set_welcome_stage(WelcomeStage::AddProvider);
                        if let Some(form) = &mut self.add_provider_form {
                            form.error = Some(format!("{provider_name}: {error}"));
                        }
                    } else {
                        self.session.update(SessionMessage::ShowError {
                            error: format!("{provider_name}: {error}"),
                        });
                    }
                } else if self.model_picker.open {
                    self.model_picker
                        .update(ModelPickerMessage::ProviderModels {
                            provider_name,
                            models: Vec::new(),
                        });
                } else if let Some(form) = &mut self.add_provider_form {
                    form.error = Some(format!("{provider_name}: {error}"));
                }
            }
            AppMessage::SessionCreated { id, title, scene } => {
                self.session.session_id = Some(id);
                self.session.session_title = Some(title);
                if self.foreground() {
                    self.session_picker.active_id = Some(id);
                }
                self.set_scene(scene);
            }
            AppMessage::SessionTitleChanged { id, title } => {
                // A late background generation for a switched-away session
                // must not clobber the active session's header.
                if self.session.session_id == Some(id) {
                    self.session.session_title = Some(title);
                }
            }
            AppMessage::SessionsLoaded { sessions } => {
                // The picker lists the sessions of *one* store, so it is filled by
                // the tab that asked for it and by no other (see `foreground`).
                if self.foreground() {
                    self.session_picker.set_sessions(sessions);
                }
            }
            AppMessage::SessionLoaded { id, title, session } => {
                let scene = session.scene.clone();
                self.session
                    .update(SessionMessage::Loaded { id, title, session });
                if self.foreground() {
                    self.session_picker.active_id = Some(id);
                }
                self.set_scene(scene);
            }
            AppMessage::SessionDeleted { id } => {
                let was_active = self.session.session_id == Some(id);
                if was_active {
                    // The picker's list is the tab-on-screen's, so only that tab
                    // can pick a successor from it; a background tab simply ends
                    // up with an empty screen.
                    let next = self
                        .foreground()
                        .then(|| self.session_picker.session_after(id))
                        .flatten();
                    if let Some(rid) = next {
                        self.session.update(SessionMessage::Reset);
                        self.ctx
                            .send(shuvarie_core::Command::LoadSession { id: rid });
                        self.close_overlay();
                    } else {
                        self.session.update(SessionMessage::Reset);
                        if self.foreground() {
                            self.close_overlay();
                        }
                    }
                } else {
                    if self.foreground() {
                        self.refresh_sessions();
                    }
                }
            }
            AppMessage::SessionError { error } => {
                self.session.update(SessionMessage::ShowError { error });
            }
            AppMessage::SessionLocked => {
                // A lock is worth saying out loud whichever tab hit it, but only
                // the tab on screen owns the open picker that gets refreshed.
                if self.session_picker.open && self.foreground() {
                    self.ctx.send(shuvarie_core::Command::ListSessions);
                } else {
                    self.warning
                        .open("This session is in use in another shuvarie instance.".into());
                }
            }
            AppMessage::LspStatus { servers } => {
                self.session
                    .sidebar
                    .update(SidebarMessage::UpdateLsp { servers });
            }
            AppMessage::LspDiagnostics { path, diagnostics } => {
                self.session
                    .update(SessionMessage::Chat(ChatMessage::LspDiagnostics {
                        path,
                        diagnostics,
                    }));
            }
            AppMessage::LspError { error } => {
                self.session.update(SessionMessage::ShowError { error });
            }
            AppMessage::McpStatus { servers } => {
                self.session
                    .sidebar
                    .update(SidebarMessage::UpdateMcp { servers });
            }
            AppMessage::McpError { error } => {
                self.session.update(SessionMessage::ShowError { error });
            }
            AppMessage::SkillsLoaded { skills, warnings } => {
                self.session.sidebar.update(SidebarMessage::UpdateSkills {
                    skills: skills.clone(),
                    warnings,
                });
                self.session.update(SessionMessage::SetSkills { skills });
            }
            AppMessage::CustomCommandsLoaded { commands, warnings } => {
                self.session.update(SessionMessage::SetCustomCommands {
                    commands: commands.clone(),
                });
                self.command_menu.set_custom_commands(&commands);
                if !warnings.is_empty() {
                    let messages: Vec<String> = warnings
                        .into_iter()
                        .map(|warning| format!("{}: {}", warning.path.display(), warning.message))
                        .collect();
                    self.warning.open(messages.join("\n"));
                }
            }
            AppMessage::ScenesLoaded {
                scenes,
                default,
                warnings,
            } => {
                self.scene_entries = scenes;
                self.scene_default = default.clone();
                if self.session.session_id.is_none() {
                    self.set_scene(default);
                }
                if !warnings.is_empty() {
                    self.warning.open(warnings.join("\n"));
                }
            }
            AppMessage::SceneChanged { name } => {
                self.set_scene(name);
            }
            AppMessage::ShellWarning { message } => {
                self.warning.open(message);
            }
            AppMessage::Warning(m) => {
                self.warning.update(m);
            }
            AppMessage::Auth(AuthMessage::Prompt {
                provider,
                verification_uri,
                user_code,
            }) => {
                self.auth.start(provider, verification_uri, user_code);
            }
            AppMessage::Auth(AuthMessage::Succeeded { provider }) => {
                if self.auth.matches(&provider) {
                    self.auth.close();
                }
                self.warning.open(format!("Signed in with {provider}."));
            }
            AppMessage::Auth(AuthMessage::Failed { provider, error }) => {
                if self.auth.matches(&provider) {
                    self.auth.close();
                }
                self.warning
                    .open(format!("Sign-in with {provider} failed: {error}"));
            }
            AppMessage::Auth(AuthMessage::Dismiss) => self.auth.close(),
            AppMessage::Auth(AuthMessage::OpenBrowser { url }) => {
                // The popup stays up while the provider polls; the browser
                // launch is fire-and-forget.
                return Some(AppEffect::OpenBrowser(url));
            }
            AppMessage::Auth(AuthMessage::CopyUrl { url }) => {
                self.auth.copied("URL copied to clipboard");
                return Some(AppEffect::CopyToClipboard(url));
            }
            AppMessage::Auth(AuthMessage::CopyCode { code }) => {
                self.auth.copied("Code copied to clipboard");
                return Some(AppEffect::CopyToClipboard(code));
            }
            AppMessage::BranchChanged => {
                // The watched `.git/HEAD` file changed: the sidebar (and the
                // collapsed footer) re-read the branch label.
                self.session
                    .update(SessionMessage::Sidebar(SidebarMessage::BranchChanged));
            }
            AppMessage::SpinnerUpdate => {
                self.session.update(SessionMessage::SpinnerUpdate);
            }
            AppMessage::ScrollbarTick => {
                self.session.update(SessionMessage::ScrollbarTick);
            }
            AppMessage::PeakTick => {
                self.session.update(SessionMessage::PeakTick);
            }
            AppMessage::PickerRefresh => {
                if self.session_picker.open {
                    self.ctx.send(shuvarie_core::Command::ListSessions);
                }
            }
        }
        None
    }

    /// Persists the chat pane's scroll position for the session being left
    /// (switch, reset, or quit) before the transition is dispatched; a no-op
    /// when no session row is loaded.
    fn save_scroll(&self) {
        // Every tab, not just the visible one: a background tab's chat is
        // scrolled at its own position, and only a switch or a quit gets the
        // chance to persist it.
        for tab in &self.tabs {
            let screen = if tab.id == self.active {
                Some(&self.session)
            } else {
                tab.screen.as_ref()
            };
            let Some((id, scroll)) = screen.and_then(SessionScreen::scroll_save) else {
                continue;
            };
            let command = shuvarie_core::Command::SaveScroll { id, scroll };
            if tab.id == self.active {
                self.ctx.send(command);
            } else {
                let _ = tab.cmd_tx.try_send(command);
            }
        }
    }

    /// Shows onboarding's closing page: the next key press hands the screen
    /// over to the session.
    fn enter_all_set(&mut self) {
        self.set_welcome_stage(WelcomeStage::AllSet);
    }

    /// Steps onboarding back to its title page, dropping the half-filled form
    /// with it.
    fn back_to_intro(&mut self) {
        self.add_provider_form = None;
        self.set_welcome_stage(WelcomeStage::Intro);
    }

    /// Moves onboarding to `stage`, keeping the overlay that routes its keys,
    /// pastes, and registry events in step with the page on screen. The welcome
    /// is told rather than assigned so that the title's entrance sweep is
    /// restarted with it whenever the page is arrived at.
    fn set_welcome_stage(&mut self, stage: WelcomeStage) {
        self.welcome.show(stage);
        self.overlay = welcome_overlay(stage);
    }

    /// Leaves the model picker: mid-onboarding it pages on to the closing
    /// screen, and in the ordinary flow it returns to the session.
    fn leave_model_picker(&mut self) {
        if self.welcome.open {
            self.enter_all_set();
        } else {
            self.close_overlay();
        }
    }

    /// Opens the provider selector popup, seeding its registry source from
    /// the `[registries] selune` entry. While onboarding is open the form
    /// takes the whole screen instead.
    fn open_add_provider(&mut self) {
        let names: Vec<String> = self
            .ctx
            .connections
            .providers
            .values()
            .map(|p| p.name.clone())
            .collect();
        let catalog_ids: Vec<String> = self
            .ctx
            .connections
            .providers
            .values()
            .filter_map(|p| p.catalog_id().map(str::to_string))
            .collect();
        let form = AddProviderForm::new(&names, &catalog_ids, &self.registries);
        self.sync_registries(form.pending_syncs());
        self.add_provider_form = Some(form);
        self.overlay = Overlay::AddProvider;
    }

    /// Opens the decision-provider dialog. When a decision connection is
    /// already active the form is seeded from it, so the dialog edits that
    /// connection in place — with no registry to pick from, re-running the form
    /// is the only way to change a model or endpoint.
    fn open_add_decision_provider(&mut self) {
        let names: Vec<String> = self
            .ctx
            .connections
            .decision_providers
            .keys()
            .cloned()
            .collect();
        let mut form = AddDecisionProviderForm::new(&names);
        if let Some(active) = &self.ctx.connections.decision {
            let provider = self
                .ctx
                .connections
                .decision_providers
                .get(&active.provider);
            form = form.prefill(
                &active.provider,
                provider.and_then(|p| p.base_url.as_deref()),
                provider.and_then(|p| p.api_key.as_deref()),
                &active.model,
            );
        }
        self.add_decision_provider_form = Some(form);
        self.overlay = Overlay::AddDecisionProvider;
    }

    /// Opens the model selector over every configured provider. Catalog-less
    /// providers whose models are not cached yet get a live `ListModels`
    /// fetch. While onboarding is open the picker takes the whole screen
    /// instead of a centred popup.
    fn open_model_picker(&mut self) {
        self.model_picker
            .open(&self.ctx.connections, &self.models, &self.registries);
        self.sync_registries(self.model_picker.pending_syncs());
        for provider_name in self.model_picker.pending_live_providers() {
            self.ctx
                .send(shuvarie_core::Command::ListModels { provider_name });
        }
        if self.welcome.open {
            // Onboarding pages through the picker: it fills the screen until a
            // model is chosen.
            self.set_welcome_stage(WelcomeStage::ModelPicker);
        } else {
            self.overlay = Overlay::ModelPicker;
        }
    }

    fn refresh_sessions(&mut self) {
        self.session_picker.loading = true;
        self.ctx.send(shuvarie_core::Command::ListSessions);
    }

    /// Opens the variant selector, or with an argument (`/variant <name>`)
    /// picks it directly: `default` clears the variant, a declared value
    /// (case-insensitive) selects it in canonical casing, anything else shows
    /// an error listing what the model declares.
    fn open_variant_picker(&mut self, args: Option<String>) {
        let Some(active) = self.ctx.connections.active.as_ref() else {
            self.session.update(SessionMessage::ShowError {
                error: "no active model".into(),
            });
            return;
        };
        let Some(model) = active.model.clone() else {
            self.session.update(SessionMessage::ShowError {
                error: "no active model".into(),
            });
            return;
        };
        let current = active.variant.clone();
        match catalog_variants(&self.ctx.connections) {
            Some(variants) => match args {
                None => {
                    self.variant_picker.open(&variants, current.as_deref());
                    self.overlay = Overlay::Variant;
                }
                Some(arg) => {
                    if let Some(variant) = variant::resolve_arg(&variants, &arg) {
                        self.send_all(shuvarie_core::Command::SelectVariant { variant });
                    } else {
                        self.session.update(SessionMessage::ShowError {
                            error: format!(
                                "unknown variant `{arg}` — available: {}, {}",
                                variant::DEFAULT_VARIANT,
                                variants.join(", ")
                            ),
                        });
                    }
                }
            },
            None => {
                self.session.update(SessionMessage::ShowError {
                    error: format!("model {model} has no variants"),
                });
            }
        }
    }

    /// Asks the active tab's core to switch scenes (`None` = the built-in
    /// Default). The core re-validates — a turn in flight, a missing interlude
    /// — and answers with `SceneChanged` (or `SceneError`), which is what moves
    /// the sidebar's scene line.
    fn request_scene(&self, name: Option<String>) {
        self.ctx.send(shuvarie_core::Command::SwitchScene { name });
    }

    /// Walks to the neighbouring scene in the configured set, wrapping at
    /// either end, and asks the core to switch to it.
    ///
    /// Scenes without an interlude cannot be entered once the session has
    /// messages, so a mid-session cycle steps over them instead of landing on a
    /// switch the core would refuse; a one-scene set (or none at all) is a
    /// no-op. The set and the current scene carry identity, so a configured
    /// scene named like the built-in Default stays distinct.
    fn cycle_scene(&mut self, forward: bool) {
        let len = self.scene_entries.len();
        if len < 2 {
            return;
        }
        let mid_session = self.session.has_messages();
        let current = self
            .scene_entries
            .iter()
            .position(|entry| entry.id == self.current_scene);
        // With no current row to stand on, start just outside the strip so the
        // forward walk begins at the first scene and the backward walk at the
        // last one.
        let start = current.unwrap_or(if forward { len - 1 } else { 0 });
        let step = if forward { 1 } else { len - 1 };
        let next = (1..len)
            .map(|offset| (start + offset * step) % len)
            .find(|idx| {
                let entry = &self.scene_entries[*idx];
                !mid_session || entry.switchable
            });
        if let Some(idx) = next {
            let name = self.scene_entries[idx].id.clone();
            self.request_scene(name);
        }
    }

    /// Records the session's current scene (`None` = built-in Default) and
    /// updates the sidebar's scene line.
    fn set_scene(&mut self, name: Option<String>) {
        self.current_scene = name.clone();
        self.session
            .sidebar
            .update(SidebarMessage::SetScene { name });
    }

    /// Opens the theme picker, or with an argument (`/theme <name[:variant]>`)
    /// applies that palette directly: `default` clears to the unset default,
    /// a selectable `name` or `name:variant` (exactly as one of the picker's
    /// choices) switches in place, anything else shows an error listing the
    /// selectable themes.
    fn open_theme_picker(&mut self, args: Option<String>) {
        match args {
            None => {
                self.theme_backup = Some(theme::current());
                self.theme_picker
                    .open(&self.theme_choices, self.current_theme_pref.as_deref());
                self.overlay = Overlay::ThemePicker;
            }
            Some(arg) => {
                if arg.eq_ignore_ascii_case("default") {
                    let colors = self
                        .theme_choices
                        .first()
                        .map(|choice| choice.colors)
                        .unwrap_or_else(theme::current);
                    self.apply_theme(None, colors);
                    return;
                }
                match self
                    .theme_choices
                    .iter()
                    .find(|choice| choice.pref.as_deref() == Some(arg.as_str()))
                {
                    Some(choice) => {
                        let colors = choice.colors;
                        self.apply_theme(choice.pref.clone(), colors);
                    }
                    None => {
                        let available: Vec<String> = self
                            .theme_choices
                            .iter()
                            .filter_map(|choice| choice.pref.clone())
                            .collect();
                        self.session.update(SessionMessage::ShowError {
                            error: format!(
                                "unknown theme `{arg}` — available: default, {}",
                                available.join(", ")
                            ),
                        });
                    }
                }
            }
        }
    }

    /// Applies a theme palette: swaps the active palette, records the pref,
    /// and persists it to the config file. `pref` = `None` selects the unset
    /// default (Faerun by the terminal's mode).
    fn apply_theme(&mut self, pref: Option<String>, colors: shuvarie_core::ThemeColors) {
        theme::set(colors);
        self.session.update(SessionMessage::ThemeChanged);
        self.current_theme_pref = pref.clone();
        self.send_all(shuvarie_core::Command::SetUiTheme { pref });
    }

    /// Repaints for the terminal's newly reported color scheme: auto themes
    /// (the unset default, or a family without an explicit variant) re-resolve
    /// for the new mode, while explicit variants keep their palette. The
    /// picker's rows and cancel target follow the mode too, so its swatches
    /// and previews stay accurate.
    fn apply_terminal_mode(&mut self, variant: ThemeVariant) {
        let choices = self.theme_set.choices(variant);
        let base = self
            .theme_set
            .resolve(self.current_theme_pref.as_deref(), variant)
            .colors;
        if self.theme_picker.open {
            self.theme_picker.refresh(&choices);
        }
        self.theme_choices = choices;
        let active = match self.theme_backup {
            // The picker is open: what cancel restores follows the terminal,
            // and a preview on screen re-resolves its highlighted row.
            Some(previous_base) => {
                self.theme_backup = Some(base);
                if theme::current() == previous_base {
                    base
                } else {
                    self.theme_picker
                        .selected()
                        .map(|choice| choice.colors)
                        .unwrap_or(base)
                }
            }
            None => base,
        };
        if theme::current() != active {
            theme::set(active);
            self.session.update(SessionMessage::ThemeChanged);
        }
    }

    /// The spinners currently animating, so the render loop can wake at the
    /// earliest next frame change.
    pub fn active_spinners(&self) -> impl Iterator<Item = SpinnerKind> + '_ {
        let inline = self.session.is_busy()
            || self.session.chat.has_running_tool_blocks()
            || self.session.side_question_running()
            || self.session.bash.running()
            || self.history_search.loading
            || self.session_picker.loading
            || self.session.sidebar.lsp_servers.iter().any(|s| {
                matches!(
                    s.status,
                    shuvarie_core::ServerStatus::Starting | shuvarie_core::ServerStatus::Stopping
                )
            });
        self.session
            .busy_spinner()
            .into_iter()
            .chain(inline.then_some(SpinnerKind::Inline))
    }

    /// The wall-clock delay until the soonest animated overlay's next frame:
    /// onboarding's title art, or the `/screensaver` scene.
    pub fn animation_wake(&self) -> Option<Duration> {
        match (
            self.welcome.animation_wake(),
            self.screensaver.animation_wake(),
        ) {
            (Some(welcome), Some(screensaver)) => Some(welcome.min(screensaver)),
            (welcome, screensaver) => welcome.or(screensaver),
        }
    }

    /// The wall-clock delay until the chat scrollbar's idle fade: the bar is
    /// drawn from the clock, so the loop has to wake once to paint it out.
    /// `None` while it is already hidden or has nothing to hide.
    pub fn scrollbar_wake(&self) -> Option<Duration> {
        self.session.scrollbar_wake()
    }

    /// The wall-clock delay until the peak/off-peak countdown's next refresh.
    /// `None` while no schedule governs the active model, so the render loop
    /// stays asleep instead of redrawing a line that cannot change.
    pub fn peak_wake(&self) -> Option<Duration> {
        self.session
            .sidebar
            .has_peak_schedule()
            .then_some(PEAK_REFRESH)
    }

    fn update_command_availability(&mut self) {
        let has_messages = self.session.has_messages();
        self.command_menu
            .set_availability(CommandAction::UndoLastTurn, has_messages);
        self.command_menu
            .set_availability(CommandAction::Replay, has_messages);
        // The tree stays openable on a cleared (empty) active path — it is the
        // way back to a forked-away branch.
        self.command_menu
            .set_availability(CommandAction::OpenTree, self.session.session_id.is_some());
        self.command_menu
            .set_availability(CommandAction::EditTitle, self.session.session_id.is_some());
        self.command_menu.set_availability(
            CommandAction::GenTitle,
            self.session.session_id.is_some() && self.session.has_user_turn(),
        );
        self.command_menu
            .set_availability(CommandAction::Export, self.session.session_id.is_some());
        self.command_menu
            .set_availability(CommandAction::Images, self.session.chat.has_images());
        // `/peak-table` only means something for a model the catalog bills on a
        // peak/off-peak schedule; without one the table would be empty.
        self.command_menu.set_availability(
            CommandAction::PeakTable,
            self.session.sidebar.has_peak_schedule(),
        );
    }

    /// Open the attachment finder over `dir` (the `/attach` argument; `None`
    /// searches the workspace root) and ask the core to rank it right away, so
    /// the dialog lists files without waiting for a keystroke.
    fn open_attach_finder(&mut self, dir: Option<String>) {
        let roots = self.attach_roots();
        let root = roots.root_for(dir.as_deref());
        self.attach.open(root, roots);
        self.overlay = Overlay::Attach;
        self.request_attach_candidates();
    }

    /// Leave the finder for whatever opened it: the `/manage-attachments` dialog
    /// it was stacked over (its pick joins that list), or the composer.
    fn close_attach_finder(&mut self) {
        self.attach.close();
        if self.manage_attachments.open {
            self.overlay = Overlay::ManageAttachments;
        } else {
            self.close_overlay();
        }
    }

    /// Send the core requests the session queued while the app edited it
    /// directly (the strip's probes). An app hop that calls a session method
    /// bypasses `SessionMessage`, so nothing else would flush them.
    fn drain_session_effects(&mut self) -> Option<AppEffect> {
        let mut first = None;
        for deferred in self.session.take_deferred_effects() {
            first = first.or(self.handle_session_effect(deferred));
        }
        first
    }

    /// Open the picker's directory prompt, prefilled with its current root.
    fn open_attach_dir_prompt(&mut self) {
        let current = self.attach.root_label();
        self.attach_dir
            .open(&current, &self.attach_roots().workspace);
        self.overlay = Overlay::AttachDir;
        self.request_attach_dir_hints();
    }

    /// Send the directory prompt's outstanding hint request, if it owes one.
    fn request_attach_dir_hints(&mut self) {
        if let Some((token, path)) = self.attach_dir.hints_request() {
            self.ctx
                .send(shuvarie_core::Command::ListDirectories { token, path });
        }
    }

    /// Re-root the picker at `arg` (what the directory prompt was given),
    /// resolved like the `/attach` argument; `hint` is the highlighted
    /// completion, used when the typed text is not itself a directory. A path
    /// that resolves to nothing leaves the prompt open with the reason, so a
    /// typo costs one edit rather than the whole trip through `Ctrl+D`.
    fn set_attach_root(&mut self, arg: &str, hint: Option<&str>) {
        let roots = self.attach_roots();
        let typed = roots.root_for(Some(arg));
        let dir = if typed.is_dir() {
            typed
        } else if let Some(hint) = hint {
            roots.root_for(Some(hint))
        } else {
            typed
        };
        if !dir.is_dir() {
            self.attach_dir
                .reject(format!("not a directory: {}", dir.to_string_lossy()));
            return;
        }
        self.attach_dir.close();
        self.attach.set_root(dir);
        self.overlay = Overlay::Attach;
        self.request_attach_candidates();
    }

    /// The roots a search path is resolved against: the active tab's workspace
    /// (the process directory when the tab has none yet) and the home
    /// directory.
    fn attach_roots(&self) -> Roots {
        let workspace = self.active_root();
        let workspace = if workspace.as_os_str().is_empty() {
            std::env::current_dir().unwrap_or_default()
        } else {
            workspace
        };
        Roots {
            workspace,
            home: dirs::home_dir(),
        }
    }

    /// Send the finder's outstanding ranking request, if it owes one.
    fn request_attach_candidates(&mut self) {
        if let Some((token, dir, query)) = self.attach.request() {
            self.ctx
                .send(shuvarie_core::Command::SearchAttachments { token, dir, query });
        }
    }

    /// Runs a built-in command action (from the Ctrl+M menu or the inline
    /// slash menu). Returns `Some(AppEffect)` when the action needs to
    /// escalate to the parent (quit).
    fn run_command(&mut self, action: CommandAction, args: Option<String>) -> Option<AppEffect> {
        match action {
            CommandAction::OpenModelSelect => {
                self.open_model_picker();
            }
            CommandAction::AddProvider => {
                self.open_add_provider();
            }
            CommandAction::ScanProviders => {
                // Onboarding owns the whole screen and paints nothing beside its
                // own page, so the dialog would never reach the terminal. The
                // command is unreachable there anyway — the composer is not live
                // until onboarding finishes.
                if !self.welcome.open {
                    let detected = shuvarie_core::provider_env::scan(&self.ctx.connections);
                    self.open_provider_scan(detected);
                }
            }
            CommandAction::AddDecisionProvider => {
                self.open_add_decision_provider();
            }
            CommandAction::Attach => {
                self.open_attach_finder(args);
            }
            CommandAction::ManageAttachments => {
                self.manage_attachments.open();
                self.overlay = Overlay::ManageAttachments;
            }
            CommandAction::OpenSessionPicker => {
                self.session_picker.open(self.session.session_id);
                self.refresh_sessions();
                self.overlay = Overlay::SessionPicker;
            }
            CommandAction::OpenTree => {
                if self.session.session_id.is_none() {
                    self.session.update(SessionMessage::ShowError {
                        error: "no active session".into(),
                    });
                } else {
                    self.ctx.send(shuvarie_core::Command::OpenTree);
                }
            }
            CommandAction::OpenScenePicker => {
                if let Some(name) = args {
                    let configured = self
                        .scene_entries
                        .iter()
                        .any(|entry| entry.id.as_deref() == Some(name.as_str()));
                    let name = if configured || name != shuvarie_core::scenes::DEFAULT_SCENE_NAME {
                        Some(name)
                    } else {
                        None
                    };
                    self.request_scene(name);
                } else {
                    self.scene_picker.open(
                        self.scene_entries.clone(),
                        self.current_scene.as_deref(),
                        self.session.has_messages(),
                    );
                    self.overlay = Overlay::Scene;
                }
            }
            CommandAction::OpenVariantPicker => {
                self.open_variant_picker(args);
            }
            CommandAction::OpenThemePicker => {
                self.open_theme_picker(args);
            }
            CommandAction::OpenCodemode => {
                self.codemode_editor.open(self.codemode_prefs);
                self.overlay = Overlay::Codemode;
            }
            CommandAction::OpenSettings => {
                self.settings_editor.open();
                self.overlay = Overlay::Settings;
                self.ctx.send(shuvarie_core::Command::LoadSettings);
            }
            CommandAction::NewSession => {
                self.save_scroll();
                self.session.update(SessionMessage::Reset);
                self.ctx.send(shuvarie_core::Command::NewSession);
            }
            CommandAction::NewTab => {
                // Spawning is async and owns the spawner, so it leaves the App
                // as an effect and comes back as `TabOpened` (or
                // `TabOpenFailed`, when the directory is not usable).
                return Some(AppEffect::SpawnTab {
                    path: args.map(|arg| self.tab_path(&arg)),
                });
            }
            CommandAction::CloseTab => {
                let closing = self.closing_tab_ids(self.active);
                let remaining = self.tabs.iter().any(|tab| !closing.contains(&tab.id));
                if !remaining {
                    // The last tab is the app: closing it would leave nothing to
                    // draw, and `/quit` already means what the user meant.
                    self.session.update(SessionMessage::ShowError {
                        error: "the last tab stays open — /quit exits shuvarie".into(),
                    });
                } else {
                    // `close_tab` hands the screen to a neighbour first, so this
                    // reports the tab being closed rather than the one left.
                    return Some(AppEffect::CloseTab { id: self.active });
                }
            }
            CommandAction::EditTitle => {
                if self.session.session_id.is_none() {
                    self.session.update(SessionMessage::ShowError {
                        error: "no active session".into(),
                    });
                } else if let Some(title) = args {
                    self.ctx.send(shuvarie_core::Command::SetTitle { title });
                } else {
                    self.title_popup.open(self.session.session_title.as_deref());
                    self.overlay = Overlay::TitleEdit;
                }
            }
            CommandAction::GenTitle => {
                if self.session.session_id.is_none() {
                    self.session.update(SessionMessage::ShowError {
                        error: "no active session".into(),
                    });
                } else {
                    self.ctx.send(shuvarie_core::Command::GenTitle);
                }
            }
            CommandAction::Export => {
                if self.session.session_id.is_none() {
                    self.session.update(SessionMessage::ShowError {
                        error: "no active session".into(),
                    });
                } else {
                    self.ctx.send(shuvarie_core::Command::ExportSession {
                        path: args.map(std::path::PathBuf::from),
                    });
                }
            }
            CommandAction::UndoLastTurn => {
                self.ctx.send(shuvarie_core::Command::ForkSession {
                    node: None,
                    summarize: false,
                    after: false,
                });
            }
            CommandAction::Replay => {
                self.ctx.send(shuvarie_core::Command::Replay);
            }
            CommandAction::Compact => {
                if self.session.session_id.is_none() {
                    self.session.update(SessionMessage::ShowError {
                        error: "no active session".into(),
                    });
                } else {
                    let instruction = args.map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
                    self.ctx
                        .send(shuvarie_core::Command::CompactSession { instruction });
                }
            }
            CommandAction::Uncompact => {
                if self.session.session_id.is_none() {
                    self.session.update(SessionMessage::ShowError {
                        error: "no active session".into(),
                    });
                } else {
                    self.ctx.send(shuvarie_core::Command::RestoreCompaction);
                }
            }
            CommandAction::Btw => {
                match args
                    .as_deref()
                    .map(str::trim)
                    .filter(|question| !question.is_empty())
                {
                    Some(question) => {
                        let side_id = self.next_side_id;
                        self.next_side_id += 1;
                        self.ctx.send(shuvarie_core::Command::SideQuestion {
                            id: side_id,
                            question: question.to_string(),
                        });
                        self.open_side_question_tab(side_id, question);
                    }
                    None => {
                        self.session.update(SessionMessage::ShowError {
                            error: "usage: /btw <question>".into(),
                        });
                    }
                }
            }
            CommandAction::Reload => {
                self.send_all(shuvarie_core::Command::Reload);
            }
            CommandAction::McpServers => {
                self.ctx.send(shuvarie_core::Command::McpList);
            }
            CommandAction::McpReconnect => {
                match args.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
                    Some(name) => {
                        self.ctx
                            .send(shuvarie_core::Command::McpReconnect { name: name.into() });
                    }
                    None => {
                        self.session.update(SessionMessage::ShowError {
                            error: "usage: /mcp-reconnect <server>".into(),
                        });
                    }
                }
            }
            CommandAction::ToggleSidebar => {
                self.session.sidebar.update(SidebarMessage::Toggle);
            }
            CommandAction::Search => {
                self.session.open_search(args.as_deref());
            }
            CommandAction::AssistedBy => {
                self.assisted_by.open(self.session.models_used.clone());
                self.overlay = Overlay::AssistedBy;
            }
            CommandAction::OpenTodos => {
                self.todo_popup.open(self.session.todo_chapter().clone());
                self.overlay = Overlay::Todos;
            }
            CommandAction::PeakTable => {
                // The command is hidden without a schedule, but typing it by
                // hand still reaches here: say why instead of opening an empty
                // table. The schedule itself is the catalog's, resolved through
                // the active connection.
                match self.active_peaks() {
                    Some(peaks) => {
                        self.peak_table.open(peaks);
                        self.overlay = Overlay::PeakTable;
                    }
                    None => {
                        self.session.update(SessionMessage::ShowError {
                            error: "the active model has no peak/off-peak pricing".into(),
                        });
                    }
                }
            }
            CommandAction::Images => {
                let effect = self
                    .session
                    .update(SessionMessage::OpenMediaViewer { sha: None });
                return effect.and_then(|effect| self.handle_session_effect(effect));
            }
            CommandAction::ClearError => {
                // The hint bar shows the session's error in place of its key
                // hints until it is dismissed: this is that dismissal, so the
                // footer goes back to the hints.
                self.session.update(SessionMessage::ClearError);
            }
            CommandAction::Screensaver => {
                // Onboarding owns the whole screen and paints nothing beside
                // its own page, so the scene would never reach the terminal.
                // The command is unreachable there anyway — the composer is not
                // live until onboarding finishes — and this only keeps the two
                // fullscreen flows from overlapping by accident.
                if !self.welcome.open {
                    self.screensaver.open();
                    self.overlay = Overlay::Screensaver;
                }
            }
            CommandAction::Quit => {
                // Quitting with an agent still running, or with other tabs to
                // lose, asks first; a lone idle tab exits as before.
                if self.any_agent_running() || self.tabs.len() > 1 {
                    self.open_confirm_quit();
                } else {
                    return Some(self.quit_now());
                }
            }
        }
        None
    }

    /// Leaves the app: cuts a running turn, persists every tab's scroll
    /// position, and asks the render loop to stop.
    fn quit_now(&mut self) -> AppEffect {
        if self.session.is_streaming() {
            self.ctx.send(shuvarie_core::Command::CancelStream);
        }
        self.save_scroll();
        AppEffect::Quit
    }

    /// Opens the quit confirmation prompt over whatever overlay is active.
    fn open_confirm_quit(&mut self) {
        self.confirm_quit.open();
        self.overlay = Overlay::ConfirmQuit;
    }

    /// Offers what an environment scan found: the confirmation dialog, or —
    /// when nothing is left to register — the reason there is nothing to
    /// confirm. Called by `/scan-providers` and by the provider dialog's scan
    /// row, so both explain an empty scan the same way.
    fn open_provider_scan(&mut self, detected: Vec<DetectedProvider>) {
        if detected.is_empty() {
            let message = "no unregistered provider API key is set in the environment".to_string();
            match &mut self.add_provider_form {
                // The dialog that asked is still up: its error row is where the
                // answer belongs.
                Some(form) => form.error = Some(message),
                None => {
                    self.session
                        .update(SessionMessage::ShowStatus { status: message });
                }
            }
            return;
        }
        // A scan that found something is the answer to whatever the form was
        // last complaining about.
        if let Some(form) = &mut self.add_provider_form {
            form.error = None;
        }
        self.provider_scan.open(detected);
        self.overlay = Overlay::ProviderScan;
    }

    /// The overlay registry events belong to. The "sync from…" picker sits
    /// over a selector, so a sync that lands while it is open still reaches the
    /// selector's registry manager underneath.
    fn registry_route(&self) -> Overlay {
        if self.overlay == Overlay::SyncFrom {
            self.sync_from_return
        } else {
            self.overlay
        }
    }

    /// Opens the "sync from…" picker (Ctrl+O) over the selector that asked for
    /// it: the copies to sync are the ones that selector's registries offer.
    fn open_sync_from(&mut self, sources: Vec<SyncSource>) {
        if sources.is_empty() || self.sync_from.open {
            return;
        }
        self.sync_from.open(sources);
        self.sync_from_return = self.overlay;
        self.overlay = Overlay::SyncFrom;
    }

    /// Closes the "sync from…" picker and hands the page back to the selector
    /// that opened it.
    fn leave_sync_from(&mut self) {
        self.sync_from.close();
        self.overlay = self.sync_from_return;
        self.sync_from_return = Overlay::None;
    }

    /// Sends one sync command per registry, on this tab's core.
    fn sync_registries(&self, syncs: Vec<(String, RegistrySource)>) {
        for (registry, source) in syncs {
            self.ctx
                .send(shuvarie_core::Command::SyncRegistry { registry, source });
        }
    }

    /// Registers the providers a scan found: one
    /// [`shuvarie_core::Command::AddProvider`] per detection, each of which
    /// persists `connections.kdl`, plus the active-provider hand-off the
    /// add-provider dialog makes. The scan already skipped every provider a
    /// connection covers, so nothing the user configured is overwritten.
    fn register_detected_providers(&mut self, detected: Vec<DetectedProvider>) {
        let count = detected.len();
        let rows = shuvarie_core::provider_env::plan(&detected);
        // Decided before the local mirror below applies the rows: the first
        // detection becomes active only where nothing was active yet, and its
        // model list is what makes that provider usable.
        let activate = match (self.ctx.connections.active.is_none(), rows.first()) {
            (true, Some((id, _))) => Some(id.clone()),
            _ => None,
        };
        // The app's copy of the connections mirrors what the cores are about to
        // write, so the status row and the next scan agree before the file
        // lands (`ConfigSaved` reloads it either way).
        shuvarie_core::provider_env::apply(&mut self.ctx.connections, &rows);
        for (id, config) in rows {
            self.send_all(shuvarie_core::Command::AddProvider { id, config });
        }
        self.session.update(SessionMessage::ShowStatus {
            status: format!(
                "registered {count} provider{} from the environment",
                if count == 1 { "" } else { "s" }
            ),
        });
        let Some(provider_name) = activate else {
            // A provider was already active, so the scan answered the whole
            // question: nothing needs a model chosen for it.
            self.close_overlay();
            return;
        };
        // A provider with no model cannot send, so the turn the dialog would
        // have taken next is taken here too: `ModelsLoaded` pages on to the
        // picker (onboarding included), or to the closing page when the
        // provider lists nothing.
        self.send_all(shuvarie_core::Command::SetActiveProvider {
            name: provider_name.clone(),
        });
        self.pending_model_pick = Some(provider_name.clone());
        self.ctx
            .send(shuvarie_core::Command::ListModels { provider_name });
        // The page underneath stays as it is: the picker is about to open over
        // it, exactly as an add-provider submit does. Only the scan dialog goes.
        self.provider_scan.close();
        self.overlay = if self.add_provider_form.is_some() {
            Overlay::AddProvider
        } else if self.welcome.open {
            welcome_overlay(self.welcome.stage)
        } else {
            Overlay::None
        };
    }

    /// Route a session effect into the core (`ctx.send`) or the app
    /// (an `AppEffect`). Extracted from the `AppMessage::Session` arm so the
    /// deferred compose-request effects (attachment probe, attachment finder
    /// ranking) drain through the same routing.
    fn handle_session_effect(&mut self, effect: SessionEffect) -> Option<AppEffect> {
        match effect {
            SessionEffect::SendMessage {
                content,
                attachments,
                model,
            } => {
                self.ctx.send(shuvarie_core::Command::SendMessage {
                    content,
                    attachments,
                    model,
                });
                None
            }
            SessionEffect::LoadMedia { hashes } => {
                self.ctx
                    .send(shuvarie_core::Command::LoadAttachmentMedia { hashes });
                None
            }
            SessionEffect::ProbeAttachments { token, paths } => {
                self.ctx
                    .send(shuvarie_core::Command::ProbeAttachments { token, paths });
                None
            }
            SessionEffect::OpenAttachFinder { dir } => {
                self.open_attach_finder(dir);
                None
            }
            SessionEffect::AttachClipboard => {
                self.ctx.send(shuvarie_core::Command::AttachClipboard);
                None
            }
            SessionEffect::OpenMediaViewer { items, selected } => {
                let items = items
                    .into_iter()
                    .map(|(sha256, name)| ViewerItem { sha256, name })
                    .collect();
                let missing = self.media_view.open(items, selected.as_deref());
                self.overlay = Overlay::MediaViewer;
                if !missing.is_empty() {
                    self.ctx
                        .send(shuvarie_core::Command::LoadAttachmentMedia { hashes: missing });
                }
                None
            }
            SessionEffect::RunBash { command } => {
                self.ctx.send(shuvarie_core::Command::RunBash { command });
                None
            }
            SessionEffect::CancelStream => {
                self.ctx.send(shuvarie_core::Command::CancelStream);
                None
            }
            SessionEffect::CloseSideQuestionTab => {
                let tab = self.staged_tab.unwrap_or(self.active);
                if self
                    .tabs
                    .iter()
                    .find(|candidate| candidate.id == tab)
                    .is_some_and(Tab::is_side_question)
                {
                    self.close_tab(tab);
                }
                None
            }
            SessionEffect::RecallSteered { stacked } => {
                self.ctx
                    .send(shuvarie_core::Command::RecallSteered { stacked });
                None
            }
            SessionEffect::AnswerQuestion { id, answers } => {
                self.ctx
                    .send(shuvarie_core::Command::AnswerQuestion { id, answers });
                None
            }
            SessionEffect::PermissionDecide { id, decision } => {
                self.ctx
                    .send(shuvarie_core::Command::PermissionDecide { id, decision });
                None
            }
            SessionEffect::PassphraseAnswer { id, passphrase } => {
                self.ctx
                    .send(shuvarie_core::Command::PassphraseAnswer { id, passphrase });
                None
            }
            SessionEffect::RunCommand { action, args } => {
                // Custom refs never reach the app (the session expands
                // them); a defensive no-op otherwise.
                if let CommandRef::Builtin(action) = action
                    && let Some(effect) = self.run_command(action, args)
                {
                    return Some(effect);
                }
                None
            }
            SessionEffect::CopyToClipboard { text } => Some(AppEffect::CopyToClipboard(text)),
        }
    }

    fn close_overlay(&mut self) {
        self.overlay = Overlay::None;
        self.attach.close();
        self.attach_dir.close();
        self.manage_attachments.close();
        self.command_menu.close();
        self.add_provider_form = None;
        self.add_decision_provider_form = None;
        self.model_picker.close();
        self.sync_from.close();
        self.sync_from_return = Overlay::None;
        self.session_picker.close();
        self.tree_popup.close();
        self.history_search.close();
        self.confirm_quit.close();
        self.provider_scan.close();
        self.title_popup.close();
        self.assisted_by.close();
        self.variant_picker.close();
        self.theme_picker.close();
        self.codemode_editor.close();
        self.settings_editor.close();
        self.settings_saving = false;
        self.todo_popup.close();
        self.peak_table.close();
        // Walking away from the theme picker repaints with the palette
        // active at open (already cleared to `None` by a selection).
        if let Some(colors) = self.theme_backup.take() {
            theme::set(colors);
            self.session.update(SessionMessage::ThemeChanged);
        }
        if self.welcome.open {
            // Onboarding outlives the dialog that was open over it: only its
            // own closing page hands the screen to the session. Keeping the
            // overlay on the stage also keeps key, paste, and registry routing
            // pointed at the page that is actually showing.
            self.overlay = welcome_overlay(self.welcome.stage);
        } else if self.screensaver.is_open() {
            // The scene outlives a dialog opened over it too: only a key press
            // on the scene dismisses it, so a path that clears the overlay has
            // to leave it pointing back at the scene. A scene still up with the
            // overlay on the session would paint the rain over keys that go to
            // the chat underneath.
            self.overlay = Overlay::Screensaver;
        }
    }

    fn active_context_length(&self) -> Option<u64> {
        catalog_context_length(&self.ctx.connections).or_else(|| {
            let active = self.ctx.connections.active.as_ref()?;
            let model = active.model.as_deref()?;
            self.models
                .get(&active.provider)?
                .iter()
                .find(|m| m.id == model)
                .and_then(|m| m.context_length.map(u64::from))
        })
    }

    /// The peak/off-peak schedule governing the active model, if the catalog
    /// declares one.
    fn active_peaks(&self) -> Option<shuvarie_core::peaks::PeakSchedule> {
        catalog_peaks(&self.ctx.connections)
    }

    fn provider_display_name(&self, id: &str) -> Option<String> {
        self.ctx
            .connections
            .providers
            .get(id)
            .map(|p| p.name.clone())
    }

    /// The label the status row shows for the active model: the catalog's
    /// display name when it has one, else the live listing's, else the model id
    /// itself.
    fn active_model_display(&self) -> Option<String> {
        let active = self.ctx.connections.active.as_ref()?;
        let model = active.model.as_deref()?;
        model_display_label(&self.ctx.connections, &self.models, &active.provider, model)
    }

    /// Applies the `[ui]` prefs from a fresh config snapshot live: the sidebar
    /// preference, copy-on-select, image rendering, and notification prefs.
    fn apply_ui_prefs(&mut self, ui: &UiPrefs) {
        let protocol = ui.image.protocol.unwrap_or(self.detected_image_protocol);
        // A config with no explicit cell size leaves rendering on the size
        // resolved at startup (configured, derived, or probed); keep it.
        let cell_size = ui.image.cell_size.or(self.ui.image.cell_size);
        let mut prefs = ui.clone();
        prefs.image.protocol = Some(protocol);
        prefs.image.cell_size = cell_size;
        self.ui = prefs.clone();
        self.notify = prefs.notify.clone();
        self.image_protocol = protocol;
        self.session.sidebar.update(SidebarMessage::SetPref {
            pref: prefs.sidebar,
        });
        self.session.update(SessionMessage::SetCopyOnSelect {
            enabled: prefs.copy_on_select,
        });
        self.session
            .update(SessionMessage::Chat(ChatMessage::ImageConfig {
                cell_size,
                protocol: Some(protocol),
            }));
        self.media_view.set_image_config(cell_size, protocol);
    }

    /// Applies the config's `keys { … }` bindings live to the app and every
    /// screen (the active tab's and each parked background tab's).
    fn apply_keys(&mut self, keys: &KeysConfig) {
        self.keys = KeyMap::new(keys.clone());
        let map = self.keys.clone();
        self.session
            .update(SessionMessage::SetKeyMap { keys: map.clone() });
        for tab in &mut self.tabs {
            if let Some(screen) = &mut tab.screen {
                screen.update(SessionMessage::SetKeyMap { keys: map.clone() });
            }
        }
    }

    fn reload_config(&mut self) {
        if let Ok(fresh) = Connections::load() {
            self.ctx.connections = fresh;
            // A config that becomes usable while onboarding is still on its
            // title page (another instance, or a hand-edited file) pages
            // straight on to the end rather than dropping the user into a
            // session halfway through the flow.
            if self.welcome.open
                && self.welcome.stage == WelcomeStage::Intro
                && shuvarie_core::catalog::has_connected_providers(&self.ctx.connections)
            {
                self.enter_all_set();
            }
            self.session.update(SessionMessage::UpdateConfig {
                provider: self
                    .ctx
                    .connections
                    .active
                    .as_ref()
                    .and_then(|a| self.provider_display_name(&a.provider)),
                model: self
                    .ctx
                    .connections
                    .active
                    .as_ref()
                    .and_then(|a| a.model.clone()),
                model_display: self.active_model_display(),
                variant: self
                    .ctx
                    .connections
                    .active
                    .as_ref()
                    .and_then(|a| a.variant.clone()),
                context_length: self.active_context_length(),
                peaks: self.active_peaks(),
            });
        }
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect) {
        // `auth`, `warning` and the "sync from…" picker are transient popups
        // that paint above every overlay; the dialogs underneath them take the
        // dim border so the stack reads top-down.
        let stacked = self.auth.open || self.warning.open || self.sync_from.open;

        if self.welcome.open {
            // Onboarding owns the whole screen: the session is not painted at
            // all, so there is nothing to fall back into until a provider is
            // configured.
            self.welcome.view(frame, area);
            match self.welcome.stage {
                WelcomeStage::AddProvider => {
                    if let Some(form) = &self.add_provider_form {
                        // The scan offer can sit over the form.
                        form.view(frame, area, stacked || self.provider_scan.open, true);
                    }
                }
                WelcomeStage::ModelPicker => self.model_picker.view(frame, area, stacked, true),
                WelcomeStage::Intro | WelcomeStage::AllSet => {}
            }
            self.provider_scan.view(frame, area, stacked);
            // The picker is the topmost dialog: only the transient popups above
            // it dim its border.
            self.sync_from
                .view(frame, area, self.auth.open || self.warning.open);
            self.view_popups(frame, area, stacked);
            return;
        }

        if self.screensaver.is_open() {
            // The scene is opaque and fullscreen, so the session is skipped rather
            // than painted under it: a chat nobody is reading should not repaint on
            // the rain's clock. The exception is the scene's own entrance, which
            // arrives over the session — the screen it is wiping away is the
            // session, so it has to be painted for there to be anything to wipe.
            if self.screensaver.sweeping_in() {
                self.view_session_page(frame, area, stacked);
            }
            self.screensaver.view(frame, area);
            self.view_popups(frame, area, stacked);
            return;
        }

        self.view_session_page(frame, area, stacked);
    }

    /// The session page: the session and every dialog that paints over it. It is
    /// what the normal path shows, and what the screensaver's scene sweeps in
    /// over, so both paint it the same way.
    fn view_session_page(&self, frame: &mut Frame<'_>, area: Rect, stacked: bool) {
        // The strip takes the top row once there is a choice to make; the
        // dialogs below still centre on the whole area, so opening one never
        // nudges the screen a row down.
        let page = if self.shows_tab_bar() {
            let [bar, page] =
                Layout::vertical([Constraint::Length(tabs::BAR_HEIGHT), Constraint::Min(0)])
                    .areas(area);
            self.view_tab_bar(frame, bar);
            page
        } else {
            area
        };
        self.session.view(frame, page);
        if let Some(form) = &self.add_provider_form {
            // The scan offer can sit over the form.
            form.view(frame, area, stacked || self.provider_scan.open, false);
        }
        if let Some(form) = &self.add_decision_provider_form {
            form.view(frame, area, stacked);
        }
        self.model_picker.view(frame, area, stacked, false);
        self.session_picker.view(frame, area, stacked);
        // The manage dialog paints under the finder it can open, so its border
        // dims while that picker is stacked over it.
        self.manage_attachments.view(
            frame,
            area,
            stacked || self.attach.open,
            self.session.pending_attachments(),
        );
        self.attach.view(frame, area, stacked);
        self.attach_dir.view(frame, area, stacked);
        self.tree_popup.view(frame, area, stacked);
        self.scene_picker.view(frame, area, stacked);
        self.variant_picker.view(frame, area, stacked);
        self.theme_picker.view(frame, area, stacked);
        self.codemode_editor.view(frame, area, stacked);
        self.settings_editor.view(frame, area, stacked);
        self.media_view.view(frame, area);
        self.history_search.view(frame, area, stacked);
        self.command_menu.view(frame, area, stacked);
        self.title_popup.view(frame, area, stacked);
        self.assisted_by.view(frame, area, stacked);
        self.provider_scan.view(frame, area, stacked);
        self.todo_popup.view(frame, area, stacked);
        self.peak_table.view(frame, area, stacked);
        // The "sync from…" picker sits over the selector that opened it and
        // under the transient popups.
        self.sync_from
            .view(frame, area, self.auth.open || self.warning.open);
        self.view_popups(frame, area, stacked);

        // A terminal on the other side of light and dark from the theme would
        // show through every cell the page leaves to it — a light theme's
        // panels floating on a dark screen. The sheet goes over what is still
        // the terminal's once everything has painted: the widgets' own
        // backgrounds are already down, and the cells they hand back to the
        // terminal (the tail of a wide symbol, a cleared popup) join the page.
        if let Some(cover) = theme::session_cover() {
            let buf = frame.buffer_mut();
            for pos in area.positions() {
                let cell = &mut buf[pos];
                if cell.bg == Color::Reset {
                    cell.set_bg(cover);
                }
            }
        }
    }

    /// Paints the tab strip: each tab's number, label, and busy mark, with the
    /// active one in the accent colour. The active tab's screen is staged into
    /// `session`, so its label and busy state are read from there.
    fn view_tab_bar(&self, frame: &mut Frame<'_>, area: Rect) {
        let entries: Vec<TabBarEntry> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(position, tab)| {
                let screen = self.tab_screen(tab);
                let label = match &tab.kind {
                    TabKind::Session => tabs::tab_label(screen, &tab.root),
                    TabKind::SideQuestion { label, .. } => label.clone(),
                };
                let busy = screen.is_some_and(screen_agent_running);
                TabBarEntry {
                    position,
                    label,
                    busy,
                    active: tab.id == self.active,
                }
            })
            .collect();
        tabs::view(frame, area, &entries);
    }

    /// Paints the dialogs that sit above whatever page is showing: the quit
    /// prompt and the two transient popups. Onboarding and the screensaver paint
    /// only their own page underneath, so both share this tail.
    fn view_popups(&self, frame: &mut Frame<'_>, area: Rect, stacked: bool) {
        self.confirm_quit.view(frame, area, stacked);
        self.auth.view(frame, area, self.warning.open);
        self.warning.view(frame, area, false);
    }
}

/// Whether a screen has agent work in flight: the busy row, a running tool
/// block, or a running `/btw` fork. A local bash run is not an agent.
fn screen_agent_running(screen: &SessionScreen) -> bool {
    screen.is_busy() || screen.chat.has_running_tool_blocks() || screen.side_question_running()
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let pop_w = area.width * percent_x / 100;
    let pop_h = area.height * percent_y / 100;
    let x = area.x + (area.width.saturating_sub(pop_w)) / 2;
    let y = area.y + (area.height.saturating_sub(pop_h)) / 2;
    Rect::new(x, y, pop_w, pop_h)
}

/// The tab label for a `/btw` side question: a one-line preview of the
/// question, marked so it reads apart from the session tabs around it.
fn side_question_label(question: &str) -> String {
    const MAX_CHARS: usize = 24;
    let flat: String = question.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut preview: String = flat.chars().take(MAX_CHARS).collect();
    if flat.chars().count() > MAX_CHARS {
        preview.push('…');
    }
    format!("btw: {preview}")
}

/// The overlay a welcome stage paints under: the interstitial pages own the
/// welcome overlay itself, while the form and the picker delegate to their own
/// dialogs — which is also how their keys, pastes, and registry events are
/// routed.
fn welcome_overlay(stage: WelcomeStage) -> Overlay {
    match stage {
        WelcomeStage::Intro | WelcomeStage::AllSet => Overlay::Welcome,
        WelcomeStage::AddProvider => Overlay::AddProvider,
        WelcomeStage::ModelPicker => Overlay::ModelPicker,
    }
}

/// The height of the list a dialog paints into `popup`: the frame's inner area
/// minus the `fixed_rows` its layout spends on everything but the list (a
/// search input, a status line, the hint bar).
fn dialog_inner_list_height(popup: Rect, fixed_rows: u16) -> Option<u16> {
    if popup.width < 2 || popup.height < 2 {
        return None;
    }
    let inner_height = popup.height - 2;
    (inner_height > fixed_rows).then(|| inner_height - fixed_rows)
}

/// The height of the list an overlay dialog paints: the dialog's inner area
/// minus the `fixed_rows` its layout spends on everything but the list (a
/// search input, a status line, the hint bar).
fn overlay_inner_list_height(
    area: Rect,
    percent_x: u16,
    percent_y: u16,
    fixed_rows: u16,
) -> Option<u16> {
    dialog_inner_list_height(centered_rect(percent_x, percent_y, area), fixed_rows)
}

fn command_menu_list_height(area: Rect) -> Option<u16> {
    // Search input + hint bar.
    overlay_inner_list_height(area, 60, 40, 2)
}

/// The model picker's list height: an onboarding page fills the viewport, the
/// ordinary popup stays centred. Either way the search input and the hint bar
/// sit outside the list.
fn model_picker_list_height(area: Rect, fullscreen: bool) -> Option<u16> {
    if fullscreen {
        return dialog_inner_list_height(fullscreen_rect(area), 2);
    }
    overlay_inner_list_height(area, 60, 60, 2)
}

/// The "sync from…" picker's list height: its dialog spends one row on the
/// hint bar.
fn sync_from_list_height(area: Rect) -> Option<u16> {
    overlay_inner_list_height(area, 50, 50, 1)
}

/// The add-provider dialog's list height for its stage: the select stage
/// spends a search input and a hint bar outside the list, the transport picker
/// only the hint bar, and the details form paints no list at all.
fn add_provider_list_height(area: Rect, stage: AddProviderStage, fullscreen: bool) -> Option<u16> {
    let fixed_rows = match stage {
        AddProviderStage::Select => 2,
        AddProviderStage::KindList => 1,
        AddProviderStage::Details => return None,
    };
    if fullscreen {
        return dialog_inner_list_height(fullscreen_rect(area), fixed_rows);
    }
    overlay_inner_list_height(area, 50, 55, fixed_rows)
}

fn session_picker_list_height(area: Rect) -> Option<u16> {
    // Query row + hint bar.
    overlay_inner_list_height(area, 64, 36, 2)
}

fn attach_list_height(area: Rect) -> Option<u16> {
    // Query row + hint bar.
    overlay_inner_list_height(area, 64, 60, 2)
}

fn manage_attachments_list_height(area: Rect) -> Option<u16> {
    // Hint bar.
    overlay_inner_list_height(area, 70, 60, 1)
}

fn history_search_list_height(area: Rect) -> Option<u16> {
    // Query input + status line + hint bar.
    overlay_inner_list_height(area, 64, 40, 3)
}

/// The `/settings` dialog's list height: the tab bar, path line, note area,
/// and hint bar sit outside the list.
fn settings_list_height(area: Rect) -> Option<u16> {
    overlay_inner_list_height(
        area,
        super::settings::POPUP_PERCENT_X,
        super::settings::POPUP_PERCENT_Y,
        super::settings::FIXED_ROWS,
    )
}

#[cfg(test)]
mod tests;
