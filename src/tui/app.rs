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
mod tests {
    use super::*;
    use crate::tui::utils::hint_label;
    use std::path::Path;
    use termina::event::{KeyCode, Modifiers};

    fn app_with(connections: Connections) -> App {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        App::new(
            UiPrefs::default(),
            KeysConfig::default(),
            CodemodePrefs::default(),
            shuvarie_core::ResolvedTheme::faerun(),
            ThemeSet::default(),
            ThemeVariant::Dark,
            RegistriesConfig::default(),
            connections,
            tx,
            120,
            WorkspaceInfo::default(),
        )
    }

    fn app_with_rx(
        connections: Connections,
    ) -> (App, tokio::sync::mpsc::Receiver<shuvarie_core::Command>) {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let app = App::new(
            UiPrefs::default(),
            KeysConfig::default(),
            CodemodePrefs::default(),
            shuvarie_core::ResolvedTheme::faerun(),
            ThemeSet::default(),
            ThemeVariant::Dark,
            RegistriesConfig::default(),
            connections,
            tx,
            120,
            WorkspaceInfo::default(),
        );
        (app, rx)
    }

    /// An app whose `ui.theme` pref is `pref` (`None` = the unset default),
    /// resolved for a dark terminal like `app_with`.
    fn app_with_theme_pref(pref: Option<&str>) -> App {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let ui = UiPrefs {
            theme: pref.map(str::to_string),
            ..UiPrefs::default()
        };
        let theme_set = ThemeSet::default();
        let detected = ThemeVariant::Dark;
        let theme = theme_set.resolve(ui.theme.as_deref(), detected);
        App::new(
            ui,
            KeysConfig::default(),
            CodemodePrefs::default(),
            theme,
            theme_set,
            detected,
            RegistriesConfig::default(),
            Connections::default(),
            tx,
            120,
            WorkspaceInfo::default(),
        )
    }

    /// Drain every command the app has sent so far (the dialogs queue more than
    /// one per edit: a hint request, then the re-ranking that follows it).
    fn take_commands(
        rx: &mut tokio::sync::mpsc::Receiver<shuvarie_core::Command>,
    ) -> Vec<shuvarie_core::Command> {
        let mut out = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            out.push(cmd);
        }
        out
    }

    fn active_session(app: &mut App) {
        app.welcome.close();
        app.overlay = Overlay::None;
        app.session.session_id = Some(uuid::Uuid::now_v7());
    }

    fn connected() -> Connections {
        let mut connections = Connections::default();
        let provider = shuvarie_core::ProviderConfig::new("Anthropic", "anthropic", None, None);
        connections.providers.insert("anthropic".into(), provider);
        connections.active = Some(shuvarie_core::Active {
            provider: "anthropic".into(),
            model: Some("claude-sonnet-4-5".into()),
            variant: None,
        });
        connections
    }

    /// A connection's active-model context window, read from the live catalog
    /// instead of a pinned literal, so a registry bump (a renamed model, a new
    /// context window) does not fail the test.
    fn catalog_context_window(catalog_id: &str, model: &str) -> u64 {
        let providers = shuvarie_core::catalog::providers();
        shuvarie_core::catalog::find_provider(&providers, catalog_id)
            .and_then(|provider| shuvarie_core::catalog::context_length(provider, model))
            .unwrap_or_else(|| panic!("no catalog `{catalog_id}` model `{model}`"))
            .max(0) as u64
    }

    /// The reasoning-effort variants the catalog declares for a model, in
    /// declared order — the expectation side of the same lookup the app makes.
    fn catalog_model_variants(catalog_id: &str, model: &str) -> Vec<String> {
        let providers = shuvarie_core::catalog::providers();
        let provider = shuvarie_core::catalog::find_provider(&providers, catalog_id)
            .unwrap_or_else(|| panic!("no catalog provider `{catalog_id}`"));
        shuvarie_core::catalog::find_model(provider, model)
            .map(shuvarie_core::catalog::model_variants)
            .unwrap_or_else(|| panic!("no catalog model `{model}` in `{catalog_id}`"))
            .to_vec()
    }

    /// A catalog model's display name, read from the live catalog instead of a
    /// pinned literal, so a registry bump does not fail the test.
    fn catalog_model_name(catalog_id: &str, model: &str) -> String {
        let providers = shuvarie_core::catalog::providers();
        let provider = shuvarie_core::catalog::find_provider(&providers, catalog_id)
            .unwrap_or_else(|| panic!("no catalog provider `{catalog_id}`"));
        shuvarie_core::catalog::model_display_name(provider, model)
            .unwrap_or_else(|| panic!("no display name for catalog model `{model}`"))
            .to_string()
    }

    /// The first model the catalog declares for `catalog_id` with no
    /// reasoning-effort variants, so the no-variant cases exercise real catalog
    /// data instead of pinning a model that may gain variants later.
    fn catalog_model_without_variants(catalog_id: &str) -> String {
        let providers = shuvarie_core::catalog::providers();
        let provider = shuvarie_core::catalog::find_provider(&providers, catalog_id)
            .unwrap_or_else(|| panic!("no catalog provider `{catalog_id}`"));
        provider
            .models
            .iter()
            .find(|model| shuvarie_core::catalog::model_variants(model).is_empty())
            .unwrap_or_else(|| panic!("catalog `{catalog_id}` has no variant-free model"))
            .id
            .clone()
    }

    #[test]
    fn catalog_context_length_maps_catalog_and_alias_model_id() {
        // The registry renames models between bumps, so the alias this test
        // exercises is the connection's own: a bare `claude-opus-4-5` still has
        // to resolve to its dated catalog snapshot.
        let mut connections = connected();
        connections.active.as_mut().unwrap().model = Some("claude-opus-4-5".into());
        let app = app_with(connections);
        assert_eq!(
            catalog_context_length(&app.ctx.connections),
            Some(catalog_context_window("anthropic", "claude-opus-4-5")),
            "connection model alias `claude-opus-4-5` must map to the dated catalog entry"
        );
    }

    fn oauth_connected() -> Connections {
        let mut connections = Connections::default();
        let provider = shuvarie_core::ProviderConfig::new("ChatGPT", "chatgpt", None, None);
        connections.providers.insert("chatgpt".into(), provider);
        connections.active = Some(shuvarie_core::Active {
            provider: "chatgpt".into(),
            model: None,
            variant: None,
        });
        connections
    }

    #[test]
    fn auth_prompt_opens_popup_and_outcome_closes_it_with_notice() {
        let mut app = app_with(oauth_connected());
        app.update(AppMessage::Auth(AuthMessage::Prompt {
            provider: "ChatGPT".into(),
            verification_uri: "https://auth.openai.com/codex/device".into(),
            user_code: "ABCD-1234".into(),
        }));
        assert!(app.auth.open, "prompt opens the popup");

        // Success closes the matching popup and surfaces a notice.
        app.update(AppMessage::Auth(AuthMessage::Succeeded {
            provider: "ChatGPT".into(),
        }));
        assert!(!app.auth.open, "success closes the popup");
        assert!(app.warning.open, "success surfaces a notice");
    }

    #[test]
    fn auth_failure_for_another_provider_leaves_the_popup_open() {
        let mut app = app_with(oauth_connected());
        app.update(AppMessage::Auth(AuthMessage::Prompt {
            provider: "ChatGPT".into(),
            verification_uri: "https://auth.openai.com/codex/device".into(),
            user_code: "ABCD-1234".into(),
        }));
        app.update(AppMessage::Auth(AuthMessage::Failed {
            provider: "GitHub Copilot".into(),
            error: "timed out".into(),
        }));
        assert!(app.auth.open, "an unrelated failure keeps the prompt up");

        app.update(AppMessage::Auth(AuthMessage::Failed {
            provider: "ChatGPT".into(),
            error: "timed out".into(),
        }));
        assert!(!app.auth.open);
        assert!(app.warning.open);
    }

    #[test]
    fn auth_open_browser_returns_an_open_browser_effect() {
        let mut app = app_with(oauth_connected());
        let effect = app.update(AppMessage::Auth(AuthMessage::OpenBrowser {
            url: "https://auth.openai.com/codex/device".into(),
        }));
        let Some(AppEffect::OpenBrowser(url)) = &effect else {
            panic!("expected an OpenBrowser effect, got {effect:?}");
        };
        assert_eq!(url, "https://auth.openai.com/codex/device");
    }

    #[tokio::test]
    async fn submitting_a_keyless_oauth_provider_kicks_off_sign_in() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.open_add_provider();
        app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
        let form = app.add_provider_form.as_mut().unwrap();
        form.name.set("ChatGPT");
        form.kind.set("chatgpt");
        form.api_key.clear();
        app.update(AppMessage::AddProvider(AddProviderMessage::Submit));
        let mut saw_login = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, shuvarie_core::Command::AuthProviderLogin { .. }) {
                saw_login = true;
            }
        }
        assert!(
            saw_login,
            "keyless chatgpt submit must send AuthProviderLogin"
        );
    }

    #[tokio::test]
    async fn submitting_an_oauth_provider_always_kicks_off_sign_in() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.open_add_provider();
        app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
        let form = app.add_provider_form.as_mut().unwrap();
        form.name.set("ChatGPT");
        form.kind.set("chatgpt");
        form.api_key.set("tok");
        app.update(AppMessage::AddProvider(AddProviderMessage::Submit));
        let mut saw_login = false;
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, shuvarie_core::Command::AuthProviderLogin { .. }) {
                saw_login = true;
            }
        }
        assert!(
            saw_login,
            "OAuth2 device-flow kinds always kick off sign-in"
        );
    }

    #[tokio::test]
    async fn the_sync_picker_sends_the_chosen_copy_and_returns_to_the_form() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.open_add_provider();
        assert!(app.overlay == Overlay::AddProvider);
        let sources = app
            .add_provider_form
            .as_ref()
            .expect("the form is open")
            .registries
            .sync_sources();
        assert_eq!(sources.len(), 2, "the built-in registry offers both copies");

        app.open_sync_from(sources);
        assert!(app.overlay == Overlay::SyncFrom);
        take_commands(&mut rx);

        // The built-in copy is the second row.
        app.update(AppMessage::SyncFrom(SyncFromMessage::Next));
        app.update(AppMessage::SyncFrom(SyncFromMessage::Select));
        assert!(
            app.overlay == Overlay::AddProvider,
            "the picker hands the page back to the selector that opened it"
        );
        let commands = take_commands(&mut rx);
        assert!(
            matches!(
                commands.as_slice(),
                [shuvarie_core::Command::SyncRegistry { registry, source }]
                    if registry == shuvarie_core::catalog::SELUNE_REGISTRY
                        && *source == RegistrySource::Builtin
            ),
            "the pick syncs the built-in registry from its bundled catalog: {commands:?}"
        );
    }

    #[tokio::test]
    async fn dismissing_the_sync_picker_sends_nothing() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.open_add_provider();
        let sources = app
            .add_provider_form
            .as_ref()
            .expect("the form is open")
            .registries
            .sync_sources();
        app.open_sync_from(sources);
        take_commands(&mut rx);

        app.update(AppMessage::SyncFrom(SyncFromMessage::Close));
        assert!(app.overlay == Overlay::AddProvider);
        assert!(take_commands(&mut rx).is_empty(), "nothing was synced");
    }

    #[tokio::test]
    async fn the_model_picker_offers_every_configured_registry_to_sync_from() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.registries.custom.push(shuvarie_core::CustomRegistry {
            name: "acme".into(),
            url: Some("https://acme.test/providers.json".into()),
            ..shuvarie_core::CustomRegistry::default()
        });
        app.open_model_picker();
        take_commands(&mut rx);

        let sources = app.model_picker.registries.sync_sources();
        let labels: Vec<&str> = sources.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Selune · online registry",
                "Selune · builtin registry",
                "acme"
            ]
        );

        app.open_sync_from(sources);
        assert!(app.overlay == Overlay::SyncFrom);
        // The custom registry is the last row.
        app.update(AppMessage::SyncFrom(SyncFromMessage::Next));
        app.update(AppMessage::SyncFrom(SyncFromMessage::Next));
        app.update(AppMessage::SyncFrom(SyncFromMessage::Select));
        assert!(app.overlay == Overlay::ModelPicker);
        let commands = take_commands(&mut rx);
        assert!(
            matches!(
                commands.as_slice(),
                [shuvarie_core::Command::SyncRegistry { registry, source }]
                    if registry == "acme" && *source == RegistrySource::Online
            ),
            "the custom registry syncs from its url: {commands:?}"
        );
    }

    #[tokio::test]
    async fn submitting_a_non_oauth_provider_sends_no_sign_in() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.open_add_provider();
        app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
        let form = app.add_provider_form.as_mut().unwrap();
        form.name.set("Acme");
        form.kind.set("openai");
        form.api_key.set("tok");
        app.update(AppMessage::AddProvider(AddProviderMessage::Submit));
        while let Ok(cmd) = rx.try_recv() {
            assert!(
                !matches!(cmd, shuvarie_core::Command::AuthProviderLogin { .. }),
                "key-based kinds must not trigger the device flow: {cmd:?}"
            );
        }
    }

    #[tokio::test]
    async fn submitting_an_env_keyed_provider_saves_the_variable() {
        // SAFETY: the test owns this variable for its whole body.
        unsafe { std::env::set_var("SHUVARIE_TEST_APP_PROVIDER_KEY", "sk-env") };
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.open_add_provider();
        app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
        let form = app.add_provider_form.as_mut().unwrap();
        form.name.set("Acme");
        form.kind.set("openai");
        // A custom provider has no catalog entry naming the variable, so pick
        // the env source directly: the popup only offers it for a set variable,
        // and `Alt+E` therefore has nothing to toggle here.
        form.key_source = crate::tui::add_provider::KeySource::Env;
        form.api_key_env.set("SHUVARIE_TEST_APP_PROVIDER_KEY");
        app.update(AppMessage::AddProvider(AddProviderMessage::Submit));

        let mut saved = None;
        while let Ok(cmd) = rx.try_recv() {
            if let shuvarie_core::Command::AddProvider { config, .. } = cmd {
                saved = Some(config);
            }
        }
        // SAFETY: the test owns this variable for its whole body.
        unsafe { std::env::remove_var("SHUVARIE_TEST_APP_PROVIDER_KEY") };
        let config = saved.expect("the env-keyed provider must be saved");
        assert_eq!(config.api_key, None, "no secret reaches the file");
        assert_eq!(
            config.api_key_env.as_deref(),
            Some("SHUVARIE_TEST_APP_PROVIDER_KEY")
        );
    }

    #[test]
    fn catalog_context_length_is_none_without_active_model() {
        let mut connections = connected();
        connections.active.as_mut().unwrap().model = None;
        assert_eq!(catalog_context_length(&connections), None);
    }

    fn detected(name: &str, env: &str) -> DetectedProvider {
        DetectedProvider {
            catalog_id: name.to_lowercase(),
            name: name.to_string(),
            env: env.to_string(),
            kind: "openai-compat".to_string(),
            base_url: None,
        }
    }

    #[tokio::test]
    async fn confirming_a_provider_scan_registers_every_detection() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        active_session(&mut app);
        app.provider_scan.open(vec![
            detected("Acme", "ACME_API_KEY"),
            detected("Beta", "BETA_API_KEY"),
        ]);
        app.overlay = Overlay::ProviderScan;

        app.update(AppMessage::ProviderScan(ProviderScanMessage::Confirm));

        let commands = take_commands(&mut rx);
        let added: Vec<_> = commands
            .iter()
            .filter_map(|cmd| match cmd {
                shuvarie_core::Command::AddProvider { config, .. } => Some(config.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            added.len(),
            2,
            "one AddProvider per detection: {commands:?}"
        );
        assert_eq!(
            added[0].api_key_env.as_deref(),
            Some("ACME_API_KEY"),
            "the connection points at the variable instead of copying the key"
        );
        assert!(added[0].api_key.is_none());
        assert_eq!(added[0].catalog.as_deref(), Some("acme"));

        // Nothing was active, so the first detection takes over and its models
        // are asked for: the user is left ready to send.
        let active = app
            .ctx
            .connections
            .active
            .as_ref()
            .map(|active| active.provider.clone())
            .expect("a scan with nothing active picks one");
        assert!(
            commands.iter().any(|cmd| matches!(
                cmd,
                shuvarie_core::Command::SetActiveProvider { name } if name == &active
            )),
            "the first detection becomes active: {commands:?}"
        );
        assert!(
            commands
                .iter()
                .any(|cmd| matches!(cmd, shuvarie_core::Command::ListModels { .. })),
            "the active provider's models are listed: {commands:?}"
        );
        assert_eq!(app.ctx.connections.providers.len(), 2);
        assert!(!app.provider_scan.open, "confirming closes the dialog");
        assert!(matches!(app.overlay, Overlay::None));
    }

    #[tokio::test]
    async fn a_provider_scan_keeps_the_active_provider() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.provider_scan
            .open(vec![detected("Acme", "ACME_API_KEY")]);
        app.overlay = Overlay::ProviderScan;

        app.update(AppMessage::ProviderScan(ProviderScanMessage::Confirm));

        let commands = take_commands(&mut rx);
        assert!(
            commands
                .iter()
                .all(|cmd| !matches!(cmd, shuvarie_core::Command::SetActiveProvider { .. })),
            "a configured machine keeps its provider: {commands:?}"
        );
        assert_eq!(
            app.ctx
                .connections
                .active
                .as_ref()
                .map(|a| a.provider.as_str()),
            Some("anthropic")
        );
    }

    #[tokio::test]
    async fn cancelling_a_provider_scan_adds_nothing() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        active_session(&mut app);
        app.provider_scan
            .open(vec![detected("Acme", "ACME_API_KEY")]);
        app.overlay = Overlay::ProviderScan;

        app.update(AppMessage::ProviderScan(ProviderScanMessage::Cancel));

        assert!(take_commands(&mut rx).is_empty());
        assert!(app.ctx.connections.providers.is_empty());
        assert!(!app.provider_scan.open);
        assert!(matches!(app.overlay, Overlay::None));
    }

    /// The provider dialog's scan row hands back every detection as an offer
    /// over the form, which stays up to be returned to.
    #[tokio::test]
    async fn the_provider_dialog_offers_a_scan_over_its_form() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        active_session(&mut app);
        app.open_add_provider();
        let _ = take_commands(&mut rx);

        app.open_provider_scan(vec![detected("Acme", "ACME_API_KEY")]);

        assert!(app.provider_scan.open);
        assert!(matches!(app.overlay, Overlay::ProviderScan));
        assert!(
            app.add_provider_form.is_some(),
            "the form stays up under the offer"
        );

        // Declining puts the list back rather than closing it.
        app.update(AppMessage::ProviderScan(ProviderScanMessage::Cancel));
        assert!(!app.provider_scan.open);
        assert!(matches!(app.overlay, Overlay::AddProvider));
        assert!(app.add_provider_form.is_some());
        assert!(app.ctx.connections.providers.is_empty());
    }

    /// An empty scan says so on the form that asked, instead of opening an
    /// offer with nothing in it.
    #[tokio::test]
    async fn an_empty_scan_from_the_dialog_reports_on_the_form() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        active_session(&mut app);
        app.open_add_provider();
        let _ = take_commands(&mut rx);

        app.open_provider_scan(Vec::new());

        assert!(!app.provider_scan.open);
        assert!(matches!(app.overlay, Overlay::AddProvider));
        let error = app
            .add_provider_form
            .as_ref()
            .and_then(|form| form.error.clone())
            .expect("the form explains why there was nothing to add");
        assert!(error.contains("no unregistered provider"), "{error}");
    }

    /// Confirming a scan opened from the dialog registers the providers and
    /// pages on to the model picker, exactly as submitting the form does: a
    /// provider with no model cannot send.
    #[tokio::test]
    async fn confirming_a_scan_from_the_dialog_pages_on_to_the_model_picker() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        active_session(&mut app);
        app.open_add_provider();
        let _ = take_commands(&mut rx);
        app.open_provider_scan(vec![detected("Acme", "ACME_API_KEY")]);

        app.update(AppMessage::ProviderScan(ProviderScanMessage::Confirm));

        let active = app
            .ctx
            .connections
            .active
            .as_ref()
            .map(|active| active.provider.clone())
            .expect("the scan activates the provider it registered");
        assert_eq!(
            app.pending_model_pick.as_deref(),
            Some(active.as_str()),
            "its model list is what the picker waits for"
        );
        assert!(
            matches!(app.overlay, Overlay::AddProvider),
            "the page stays up while the models load"
        );

        // The models arriving pages on to the picker over that page.
        app.update(AppMessage::ModelsLoaded {
            provider_name: active,
            models: vec![named_live_model("acme-1", "Acme One")],
        });
        assert!(app.model_picker.open);
        assert!(matches!(app.overlay, Overlay::ModelPicker));
    }

    #[test]
    fn catalog_model_display_name_maps_the_catalog_model_id() {
        // The registry renames models between bumps, so the alias this test
        // exercises is the connection's own: a bare `claude-opus-4-5` still has
        // to resolve to its dated catalog snapshot.
        let mut connections = connected();
        connections.active.as_mut().unwrap().model = Some("claude-opus-4-5".into());
        assert_eq!(
            catalog_model_display_name(&connections, "anthropic", "claude-opus-4-5"),
            Some(catalog_model_name("anthropic", "claude-opus-4-5")),
            "the model's display name must come from the catalog"
        );
    }

    #[test]
    fn catalog_model_display_name_is_none_for_an_unknown_model() {
        let connections = connected();
        assert_eq!(
            catalog_model_display_name(&connections, "anthropic", "not-a-real-model"),
            None,
            "an unknown model has no catalog display name"
        );
    }

    #[test]
    fn active_model_display_falls_back_to_the_model_id() {
        let mut connections = connected();
        connections.active.as_mut().unwrap().model = Some("not-a-real-model".into());
        let app = app_with(connections);
        assert_eq!(
            app.active_model_display(),
            Some("not-a-real-model".into()),
            "an uncatalogued model keeps its id as the label"
        );
    }

    #[test]
    fn active_model_display_prefers_the_catalog_name_over_the_live_listing() {
        let mut connections = connected();
        connections.active.as_mut().unwrap().model = Some("claude-opus-4-5".into());
        let mut app = app_with(connections);
        app.models.insert(
            "anthropic".into(),
            vec![named_live_model("claude-opus-4-5", "Live Claude Opus 4.5")],
        );
        assert_eq!(
            app.active_model_display(),
            Some(catalog_model_name("anthropic", "claude-opus-4-5")),
            "the catalog's name wins over the live listing's"
        );
    }

    #[test]
    fn active_model_display_uses_the_live_listing_name_when_the_catalog_has_none() {
        let mut connections = connected();
        connections.active.as_mut().unwrap().model = Some("acme-mini".into());
        let mut app = app_with(connections);
        app.models.insert(
            "anthropic".into(),
            vec![named_live_model("acme-mini", "Acme Mini")],
        );
        assert_eq!(
            app.active_model_display(),
            Some("Acme Mini".into()),
            "a model outside the catalog keeps its live listing's name"
        );
    }

    #[test]
    fn catalog_context_length_uses_connection_catalog_field() {
        let mut connections = connected();
        // An exact catalog id, so this covers the direct-hit path the `catalog`
        // field resolves through.
        connections.active.as_mut().unwrap().model = Some("claude-sonnet-4-6".into());
        let pc = connections.providers.get_mut("anthropic").unwrap();
        *pc = pc.clone().with_catalog(Some("anthropic"));
        assert_eq!(
            catalog_context_length(&connections),
            Some(catalog_context_window("anthropic", "claude-sonnet-4-6")),
            "explicit `catalog` field must drive the Selune lookup"
        );
    }

    #[test]
    fn catalog_context_length_resolves_tagged_ollama_cloud_variant() {
        let mut connections = Connections::default();
        let provider = shuvarie_core::ProviderConfig::new("Ollama Cloud", "ollama", None, None)
            .with_catalog(Some("ollama-cloud"));
        connections
            .providers
            .insert("ollama-cloud".into(), provider);
        connections.active = Some(shuvarie_core::Active {
            provider: "ollama-cloud".into(),
            model: Some("glm-5.3-flash".into()),
            variant: None,
        });
        assert_eq!(
            catalog_context_length(&connections),
            Some(catalog_context_window("ollama-cloud", "glm-5.3-flash")),
            "untagged connection model `glm-5.3-flash` must map to the tagged catalog entry"
        );
    }

    /// A connection on `catalog_id`, pinned to that provider's default large
    /// model so a registry bump renaming models does not fail the test.
    /// A connection on `provider`'s `model`, read from the embedded catalog
    /// rather than a pinned id, so a registry revision cannot stale the
    /// fixture.
    fn connection_on(provider: &selune::Provider, model: &str) -> Connections {
        let id = provider.id.0.clone();
        let config = shuvarie_core::ProviderConfig::new(id.clone(), id.clone(), None, None)
            .with_catalog(Some(provider.id.0.as_str()));
        let mut connections = Connections::default();
        connections.providers.insert(id.clone(), config);
        connections.active = Some(shuvarie_core::Active {
            provider: id,
            model: Some(model.to_string()),
            variant: None,
        });
        connections
    }

    /// A catalog model that bills peak hours — provider-wide or its own — with
    /// its provider.
    fn scheduled_model() -> (selune::Provider, String) {
        let providers = shuvarie_core::catalog::providers();
        providers
            .iter()
            .find_map(|provider| {
                provider
                    .models
                    .iter()
                    .find(|m| provider.peaks_for(m).is_some_and(|p| !p.periods.is_empty()))
                    .map(|m| (provider.clone(), m.id.clone()))
            })
            .expect("the embedded catalog declares a peak schedule")
    }

    /// A catalog model with no peak schedule at all, exact id first so the
    /// lookup cannot land on a differently scheduled alias.
    fn unscheduled_model() -> (selune::Provider, String) {
        let providers = shuvarie_core::catalog::providers();
        providers
            .iter()
            .find_map(|provider| {
                provider
                    .models
                    .iter()
                    .find(|m| provider.peaks_for(m).is_none_or(|p| p.periods.is_empty()))
                    .map(|m| (provider.clone(), m.id.clone()))
            })
            .expect("the embedded catalog declares a model without a peak schedule")
    }

    #[test]
    fn catalog_peaks_resolves_the_active_models_schedule() {
        let (provider, model) = scheduled_model();
        let expected = provider
            .peaks_for(provider.model(&model).expect("the model"))
            .expect("a schedule")
            .timezone;
        let connections = connection_on(&provider, &model);
        let schedule = catalog_peaks(&connections).expect("a scheduled catalog model");
        assert_eq!(schedule.timezone(), expected);
    }

    #[test]
    fn catalog_peaks_is_none_without_a_schedule() {
        let (provider, model) = unscheduled_model();
        let connections = connection_on(&provider, &model);
        assert!(
            catalog_peaks(&connections).is_none(),
            "{} {model} declares no peak windows",
            provider.id.0
        );
        assert!(
            catalog_peaks(&connected()).is_none(),
            "a connection outside the catalog has no schedule"
        );
    }

    #[test]
    fn peak_wake_is_armed_only_while_a_schedule_is_installed() {
        let (scheduled, model) = scheduled_model();
        let app = app_with(connection_on(&scheduled, &model));
        assert_eq!(app.peak_wake(), Some(PEAK_REFRESH));

        let (unscheduled, model) = unscheduled_model();
        assert!(
            app_with(connection_on(&unscheduled, &model))
                .peak_wake()
                .is_none(),
            "no schedule, no countdown to refresh"
        );
    }

    /// The one effect a finished turn queued, or a panic naming what came back
    /// instead.
    fn sole_notice(app: &mut App) -> (Option<String>, Vec<PathBuf>) {
        let effects = app.take_pending_effects();
        assert_eq!(effects.len(), 1, "expected one effect, got {effects:?}");
        match effects.into_iter().next() {
            Some(AppEffect::Notify { body, sounds }) => (body, sounds),
            other => panic!("expected a Notify effect, got {other:?}"),
        }
    }

    fn done(app: &mut App) {
        assert!(
            app.update(AppMessage::Session(SessionMessage::Chat(
                ChatMessage::StreamDone
            )))
            .is_none(),
            "a finished turn returns no app effect"
        );
    }

    #[test]
    fn a_finished_turn_queues_a_desktop_notification() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.session.session_title = Some("Fix the login bug".into());
        done(&mut app);
        let (body, sounds) = sole_notice(&mut app);
        assert_eq!(
            body.as_deref(),
            Some("Shuvarie — agent completed: Fix the login bug")
        );
        assert_eq!(
            sounds,
            notify::candidates(None, DEFAULT_NOTIFY_SOUNDS),
            "with no sound named, the sound is on by default and the platform's own list plays"
        );
    }

    #[test]
    fn a_finished_turn_without_a_session_title_names_the_app() {
        let mut app = app_with(connected());
        app.session.session_title = Some("\n".into());
        done(&mut app);
        assert_eq!(sole_notice(&mut app).0.as_deref(), Some("Shuvarie"));
    }

    #[test]
    fn a_failed_turn_notifies_with_the_error_and_its_sound() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.notify.error_sound_file = Some(PathBuf::from("~/.local/share/sounds/error.oga"));
        app.update(AppMessage::Session(SessionMessage::Chat(
            ChatMessage::StreamError {
                error: "provider returned 500\nretry later".into(),
            },
        )));
        let (body, sounds) = sole_notice(&mut app);
        assert_eq!(
            body.as_deref(),
            Some("Shuvarie — agent error: provider returned 500"),
            "the toast carries the first line of the failure"
        );
        assert_eq!(
            sounds,
            [PathBuf::from("~/.local/share/sounds/error.oga")],
            "a named error sound is played alone, unexpanded (the player expands it)"
        );
    }

    /// With no error sound of its own named, a failure plays the platform's
    /// preference order — on Linux, KDE's Ocean theme before the FreeDesktop
    /// one — and the player picks the first of them the host has.
    #[test]
    fn a_failed_turn_with_no_named_sound_plays_the_platform_list() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::Chat(
            ChatMessage::StreamError {
                error: "connection reset".into(),
            },
        )));
        assert_eq!(
            sole_notice(&mut app).1,
            notify::candidates(None, DEFAULT_NOTIFY_ERROR_SOUNDS),
            "the whole list travels, in order"
        );
    }

    #[test]
    fn turning_the_toast_off_leaves_a_sound_only_notification() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.notify.toast = false;
        done(&mut app);
        let (body, sounds) = sole_notice(&mut app);
        assert!(body.is_none(), "`disabled #true` drops the toast");
        assert_eq!(
            sounds,
            notify::candidates(None, DEFAULT_NOTIFY_SOUNDS),
            "with no sound named, the platform's own list is played"
        );
    }

    #[test]
    fn turning_the_sound_off_leaves_a_toast_only_notification() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.notify.sound = false;
        done(&mut app);
        let (body, sounds) = sole_notice(&mut app);
        assert!(body.is_some(), "`sound #false` keeps the toast");
        assert!(sounds.is_empty(), "`sound #false` silences the audio");
    }

    #[test]
    fn notifications_off_queue_nothing() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.notify.toast = false;
        app.notify.sound = false;
        done(&mut app);
        assert!(app.take_pending_effects().is_empty());
    }

    #[test]
    fn a_scheduled_retry_does_not_notify() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::RetryScheduled {
            reason: "connection reset".into(),
            message: "connection reset by peer".into(),
            attempt: 1,
            max_attempts: 3,
            delay_ms: 500,
        }));
        assert!(app.take_pending_effects().is_empty());
    }

    #[test]
    fn a_cancelled_stream_does_not_notify() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::Chat(
            ChatMessage::StreamCancelled,
        )));
        assert!(app.take_pending_effects().is_empty());
    }

    /// A prompt to pick from, `header` short and `question` long.
    fn question(header: &str, question: &str) -> shuvarie_core::QuestionPrompt {
        shuvarie_core::QuestionPrompt {
            question: question.into(),
            header: header.into(),
            options: vec![shuvarie_core::question::QuestionOption {
                label: "a".into(),
                description: String::new(),
            }],
            multiple: false,
            custom: false,
        }
    }

    /// The turn parks on the user at a permission ask: away from the terminal
    /// that is invisible, so it notifies like a finished turn does (and plays
    /// the sound the completion note plays).
    #[test]
    fn a_permission_prompt_notifies_with_the_request() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::PermissionRequested {
            id: 3,
            description: "Run `cargo test`\n(the suite takes a minute)".into(),
            allow_session: true,
            allow_dir: false,
        }));
        let (body, sounds) = sole_notice(&mut app);
        assert_eq!(
            body.as_deref(),
            Some("Shuvarie — waiting for permission: Run `cargo test`"),
            "the toast carries the first line of the ask"
        );
        assert_eq!(
            sounds,
            notify::candidates(None, DEFAULT_NOTIFY_SOUNDS),
            "a prompt sounds like a completed turn"
        );
    }

    /// A question prompt blocks the turn the same way, so it notifies too —
    /// with the header, the short label the model wrote for the toast-sized
    /// form of the question.
    #[test]
    fn a_question_prompt_notifies_with_its_header() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::QuestionAsked {
            id: 4,
            questions: vec![question("Pick", "Which database?\nTwo are supported.")],
        }));
        assert_eq!(
            sole_notice(&mut app).0.as_deref(),
            Some("Shuvarie — waiting for an answer: Pick")
        );
    }

    /// Without a header the question itself is the only text there is.
    #[test]
    fn a_question_without_a_header_notifies_with_the_question() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::QuestionAsked {
            id: 5,
            questions: vec![question("  ", "Which database?\nTwo are supported.")],
        }));
        assert_eq!(
            sole_notice(&mut app).0.as_deref(),
            Some("Shuvarie — waiting for an answer: Which database?"),
            "a blank header falls back to the question, first line only"
        );
    }

    /// A prompt with no questions still names what the turn waits on.
    #[test]
    fn a_question_prompt_without_questions_still_notifies() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::QuestionAsked {
            id: 6,
            questions: Vec::new(),
        }));
        assert_eq!(
            sole_notice(&mut app).0.as_deref(),
            Some("Shuvarie — waiting for an answer")
        );
    }

    /// A GPG loopback passphrase prompt parks the shell command until the user
    /// answers, so it notifies like the other blocking prompts — naming the
    /// command that asked.
    #[test]
    fn a_gpg_passphrase_prompt_notifies_with_the_command() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::PassphraseRequested {
            id: 8,
            prompt: "Enter passphrase:".into(),
            command: "git commit -m \"sign the release\"".into(),
            attempt: 1,
            max_attempts: 3,
        }));
        let (body, sounds) = sole_notice(&mut app);
        assert_eq!(
            body.as_deref(),
            Some("Shuvarie — waiting for a GPG passphrase: git commit -m \"sign the release\"")
        );
        assert_eq!(sounds, notify::candidates(None, DEFAULT_NOTIFY_SOUNDS));
    }

    #[test]
    fn turning_both_notifications_off_silences_a_waiting_prompt() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.notify.toast = false;
        app.notify.sound = false;
        app.update(AppMessage::Session(SessionMessage::PermissionRequested {
            id: 7,
            description: "Run `cargo test`".into(),
            allow_session: false,
            allow_dir: false,
        }));
        assert!(app.take_pending_effects().is_empty());
    }

    #[test]
    fn window_title_falls_back_to_new_session_title() {
        let app = app_with(connected());
        assert_eq!(app.window_title(), "Shuvarie — New Session");
    }

    #[test]
    fn window_title_falls_back_to_new_session_title_without_connections() {
        let app = app_with(Connections::default());
        assert_eq!(app.window_title(), "Shuvarie — New Session");
    }

    #[test]
    fn window_title_prefers_session_title() {
        let mut app = app_with(connected());
        app.session.session_title = Some("Fix the login bug".into());
        assert_eq!(app.window_title(), "Shuvarie — Fix the login bug");
    }

    #[test]
    fn window_title_uses_first_line_of_session_title() {
        let mut app = app_with(Connections::default());
        app.session.session_title = Some("multi\nline".into());
        assert_eq!(app.window_title(), "Shuvarie — multi");
    }

    #[test]
    fn window_title_falls_back_when_session_title_is_blank() {
        let mut app = app_with(connected());
        app.session.session_title = Some("\n".into());
        assert_eq!(app.window_title(), "Shuvarie — New Session");
    }

    #[test]
    fn ctrl_c_clears_the_draft_then_quits_even_while_streaming() {
        let mut app = app_with(connected());
        app.welcome.close();
        app.overlay = Overlay::None;
        app.session.update(SessionMessage::TurnStarted {
            content: "hi".into(),
            attachments: Vec::new(),
            steered: false,
        });
        app.session
            .update(SessionMessage::Chat(ChatMessage::TokenReceived {
                content: "answer".into(),
            }));
        app.session.input.buffer.set("draft");
        let key =
            termina::event::KeyEvent::new(KeyCode::Char('c'), termina::event::Modifiers::CONTROL);
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(key))),
            Some(AppMessage::Session(SessionMessage::Text(
                TextAreaMessage::Clear
            )))
        ));
        app.update(AppMessage::Session(SessionMessage::Text(
            TextAreaMessage::Clear,
        )));
        assert!(app.session.input.is_empty(), "draft is cleared");
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(key))),
            Some(AppMessage::RequestQuit)
        ));
        app.update(AppMessage::RequestQuit);
        assert!(app.confirm_quit.open, "quit prompt opens");
        assert!(matches!(app.overlay, Overlay::ConfirmQuit));
    }

    #[test]
    fn welcome_ctrl_c_opens_the_quit_prompt_and_confirming_quits() {
        let mut app = app_with(Connections::default());
        assert!(app.welcome.open, "welcome starts open without providers");
        let key =
            termina::event::KeyEvent::new(KeyCode::Char('c'), termina::event::Modifiers::CONTROL);
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(key))),
            Some(AppMessage::Welcome(WelcomeMessage::RequestQuit))
        ));
        app.update(AppMessage::Welcome(WelcomeMessage::RequestQuit));
        assert!(app.confirm_quit.open, "quit prompt opens over welcome");
        assert!(matches!(app.overlay, Overlay::ConfirmQuit));

        // The second Ctrl+C is routed by the confirm prompt itself.
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(key))),
            Some(AppMessage::ConfirmQuit)
        ));
        assert!(matches!(
            app.update(AppMessage::ConfirmQuit),
            Some(AppEffect::Quit)
        ));
    }

    #[test]
    fn canceling_the_quit_prompt_restores_the_previous_screen() {
        let mut app = app_with(Connections::default());
        app.update(AppMessage::Welcome(WelcomeMessage::RequestQuit));
        assert!(matches!(app.overlay, Overlay::ConfirmQuit));

        app.update(AppMessage::CancelQuit);
        assert!(!app.confirm_quit.open, "cancel closes the prompt");
        assert!(app.welcome.open);
        assert!(matches!(app.overlay, Overlay::Welcome));

        // Outside the welcome screen, cancel still returns to the session.
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::RequestQuit);
        app.update(AppMessage::CancelQuit);
        assert!(matches!(app.overlay, Overlay::None));
    }

    #[test]
    fn quit_on_an_idle_single_tab_exits_without_a_prompt() {
        let (mut app, _receivers) = app_with_tabs(1);
        let effect = app.run_command(CommandAction::Quit, None);
        assert!(matches!(effect, Some(AppEffect::Quit)));
        assert!(!app.confirm_quit.open, "a lone idle tab needs no prompt");
        assert!(matches!(app.overlay, Overlay::None));
    }

    #[test]
    fn quit_confirms_while_an_agent_is_running() {
        let (mut app, mut receivers) = app_with_tabs(1);
        app.update(AppMessage::Session(SessionMessage::TurnStarted {
            content: "hi".into(),
            attachments: Vec::new(),
            steered: false,
        }));
        app.update(AppMessage::Session(SessionMessage::Chat(
            ChatMessage::TokenReceived {
                content: "answer".into(),
            },
        )));
        assert!(app.session.is_busy());

        assert!(
            app.run_command(CommandAction::Quit, None).is_none(),
            "the command waits for confirmation"
        );
        assert!(app.confirm_quit.open, "quit prompt opens");
        assert!(matches!(app.overlay, Overlay::ConfirmQuit));

        assert!(app.update(AppMessage::CancelQuit).is_none());
        assert!(!app.confirm_quit.open);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(app.session.is_busy(), "canceling leaves the turn running");
        assert!(
            take_commands(&mut receivers[0]).is_empty(),
            "nothing is cancelled before confirming"
        );

        assert!(app.run_command(CommandAction::Quit, None).is_none());
        let effect = app.update(AppMessage::ConfirmQuit);
        assert!(matches!(effect, Some(AppEffect::Quit)));
        assert!(!app.confirm_quit.open);
        let commands = take_commands(&mut receivers[0]);
        assert!(
            commands
                .iter()
                .any(|cmd| matches!(cmd, shuvarie_core::Command::CancelStream)),
            "the running turn is cut on the way out: {commands:?}"
        );
    }

    #[test]
    fn quit_confirms_when_another_tab_is_open() {
        let (mut app, _receivers) = app_with_tabs(2);
        assert!(!app.any_agent_running(), "both tabs are idle");
        assert!(app.run_command(CommandAction::Quit, None).is_none());
        assert!(app.confirm_quit.open, "other tabs are worth a prompt");
        assert!(matches!(app.overlay, Overlay::ConfirmQuit));

        assert!(app.update(AppMessage::CancelQuit).is_none());
        assert!(!app.confirm_quit.open);
        assert_eq!(app.tabs.len(), 2, "canceling keeps every tab");
        assert!(matches!(app.overlay, Overlay::None));
    }

    #[test]
    fn typed_quit_goes_through_the_confirmation() {
        let (mut app, _receivers) = app_with_tabs(2);
        app.session.input.buffer.set("/quit");
        let effect = app.update(AppMessage::Session(SessionMessage::Text(
            TextAreaMessage::Submit,
        )));
        assert!(effect.is_none(), "the slash command only raises the prompt");
        assert!(app.confirm_quit.open);
        assert!(matches!(app.overlay, Overlay::ConfirmQuit));
        assert!(matches!(
            app.update(AppMessage::ConfirmQuit),
            Some(AppEffect::Quit)
        ));
    }

    #[test]
    fn typed_exit_is_typed_quit() {
        let (mut app, _receivers) = app_with_tabs(2);
        app.session.input.buffer.set("/exit");
        let effect = app.update(AppMessage::Session(SessionMessage::Text(
            TextAreaMessage::Submit,
        )));
        assert!(effect.is_none(), "the slash command only raises the prompt");
        assert!(app.confirm_quit.open, "`/exit` asks like `/quit`");
        assert!(matches!(app.overlay, Overlay::ConfirmQuit));
        assert!(matches!(
            app.update(AppMessage::ConfirmQuit),
            Some(AppEffect::Quit)
        ));
    }

    fn live_model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: Some(id.to_string()),
            context_length: Some(4096),
            description: None,
            r#type: None,
            created_at: None,
            owned_by: None,
            max_output_tokens: None,
            supports_tool_calls: None,
        }
    }

    /// A live model listing entry that carries its own display name.
    fn named_live_model(id: &str, name: &str) -> Model {
        Model {
            name: Some(name.to_string()),
            ..live_model(id)
        }
    }

    /// Walks onboarding from its title page to the point where the first
    /// provider has been submitted and its live models are pending.
    fn onboard_pending_provider(app: &mut App) -> String {
        app.update(AppMessage::Welcome(WelcomeMessage::Advance));
        assert_eq!(app.welcome.stage, WelcomeStage::AddProvider);
        app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
        {
            let form = app.add_provider_form.as_mut().expect("the form is open");
            form.name.set("Local Ollama");
            form.kind.set("ollama");
        }
        app.update(AppMessage::AddProvider(AddProviderMessage::Submit));
        app.pending_model_pick
            .clone()
            .expect("submitting names the provider its model is pending for")
    }

    /// The connection state the core saves after `AddProvider`, as the
    /// `ConfigSaved` reload would leave it: the provider exists and is active,
    /// with no model yet.
    fn connect_after_add(app: &mut App, id: &str) {
        app.ctx.connections.providers.insert(
            id.to_string(),
            shuvarie_core::ProviderConfig::new("Local Ollama", "ollama", None, None),
        );
        app.ctx.connections.active = Some(shuvarie_core::Active {
            provider: id.to_string(),
            model: None,
            variant: None,
        });
    }

    #[test]
    fn onboarding_reaches_the_session_only_through_a_picked_model() {
        let mut app = app_with(Connections::default());
        assert!(app.welcome.open, "no providers: onboarding starts");
        assert_eq!(app.welcome.stage, WelcomeStage::Intro);
        assert!(matches!(app.overlay, Overlay::Welcome));

        // Any key press on the title page opens the first-provider form.
        let press = termina::event::KeyEvent::new(KeyCode::Char(' '), Modifiers::NONE);
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(press))),
            Some(AppMessage::Welcome(WelcomeMessage::Advance))
        ));
        let provider = onboard_pending_provider(&mut app);
        assert!(matches!(app.overlay, Overlay::AddProvider));
        assert!(app.add_provider_form.is_some(), "the form fills the screen");

        // The live model list pages on to the picker…
        connect_after_add(&mut app, &provider);
        app.update(AppMessage::ModelsLoaded {
            provider_name: provider.clone(),
            models: vec![live_model("llama3")],
        });
        assert_eq!(app.welcome.stage, WelcomeStage::ModelPicker);
        assert!(matches!(app.overlay, Overlay::ModelPicker));
        assert!(app.model_picker.open);

        // …choosing a model moves to the closing screen…
        app.update(AppMessage::ModelPicker(ModelPickerMessage::Select));
        assert_eq!(app.welcome.stage, WelcomeStage::AllSet);
        assert!(matches!(app.overlay, Overlay::Welcome));
        assert!(app.welcome.open, "the closing screen is still onboarding");

        // …and the next key press hands the screen to the session.
        app.update(AppMessage::Welcome(WelcomeMessage::Advance));
        assert!(!app.welcome.open);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(
            app.add_provider_form.is_none(),
            "the flow's dialogs go with it"
        );
    }

    #[test]
    fn escaping_the_first_form_page_walks_back_to_the_title() {
        let mut app = app_with(Connections::default());
        app.update(AppMessage::Welcome(WelcomeMessage::Advance));
        assert_eq!(app.welcome.stage, WelcomeStage::AddProvider);

        app.update(AppMessage::AddProvider(AddProviderMessage::Cancel));
        assert_eq!(app.welcome.stage, WelcomeStage::Intro, "back to the title");
        assert!(matches!(app.overlay, Overlay::Welcome));
        assert!(
            app.add_provider_form.is_none(),
            "the half-filled form is dropped"
        );
        assert!(app.welcome.open, "onboarding is still running");
    }

    #[test]
    fn escape_asks_to_quit_from_the_title_but_stays_the_forms_key() {
        let esc =
            || termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
        let mut app = app_with(Connections::default());

        // The title page: Esc reaches the quit prompt through the router.
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(esc()))),
            Some(AppMessage::Welcome(WelcomeMessage::RequestQuit))
        ));
        app.update(AppMessage::Welcome(WelcomeMessage::RequestQuit));
        assert!(app.confirm_quit.open, "Esc opens the prompt over the title");

        // Cancelling drops back onto the page it was asked from.
        app.update(AppMessage::CancelQuit);
        assert!(matches!(app.overlay, Overlay::Welcome));
        assert_eq!(app.welcome.stage, WelcomeStage::Intro);

        // The form page: Esc is still the form's own key, and walks back.
        app.update(AppMessage::Welcome(WelcomeMessage::Advance));
        assert_eq!(app.welcome.stage, WelcomeStage::AddProvider);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(esc())))
            .expect("the form captures Esc");
        assert!(matches!(
            msg,
            AppMessage::AddProvider(AddProviderMessage::Cancel)
        ));
        app.update(msg);
        assert_eq!(app.welcome.stage, WelcomeStage::Intro);
        assert!(
            !app.confirm_quit.open,
            "the form's Esc cancels the form, it does not ask to quit"
        );
    }

    #[test]
    fn a_provider_with_no_models_skips_the_picker() {
        let mut app = app_with(Connections::default());
        let provider = onboard_pending_provider(&mut app);

        app.update(AppMessage::ModelsLoaded {
            provider_name: provider,
            models: Vec::new(),
        });
        assert_eq!(app.welcome.stage, WelcomeStage::AllSet);
        assert!(!app.model_picker.open, "there was nothing to choose");
    }

    #[test]
    fn a_failed_model_list_returns_to_the_form_with_the_error() {
        let mut app = app_with(Connections::default());
        let provider = onboard_pending_provider(&mut app);

        app.update(AppMessage::ModelsError {
            provider_name: provider,
            error: "unauthorized".into(),
        });
        assert_eq!(app.welcome.stage, WelcomeStage::AddProvider);
        assert!(matches!(app.overlay, Overlay::AddProvider));
        let error = app
            .add_provider_form
            .as_ref()
            .unwrap()
            .error
            .clone()
            .expect("the failure is shown where it can be corrected");
        assert!(error.contains("unauthorized"), "{error}");
    }

    #[test]
    fn ctrl_c_quits_from_the_form_and_picker_pages() {
        let key = termina::event::KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL);
        for stage in [WelcomeStage::AddProvider, WelcomeStage::ModelPicker] {
            let mut app = app_with(Connections::default());
            let provider = onboard_pending_provider(&mut app);
            connect_after_add(&mut app, &provider);
            if stage == WelcomeStage::ModelPicker {
                app.update(AppMessage::ModelsLoaded {
                    provider_name: provider,
                    models: vec![live_model("llama3")],
                });
            }
            assert_eq!(app.welcome.stage, stage);

            assert!(
                matches!(
                    app.map_event(Event::Terminal(TermEvent::Key(key))),
                    Some(AppMessage::Welcome(WelcomeMessage::RequestQuit))
                ),
                "Ctrl+C on {stage:?}"
            );
            app.update(AppMessage::Welcome(WelcomeMessage::RequestQuit));
            assert!(app.confirm_quit.open, "{stage:?}: the quit prompt opens");

            // Cancelling drops the page back under the prompt.
            app.update(AppMessage::CancelQuit);
            assert_eq!(app.welcome.stage, stage);
            assert!(matches!(app.overlay, ref o if *o == welcome_overlay(stage)));
            assert!(
                app.welcome.open,
                "{stage:?}: onboarding survives the prompt"
            );
        }
    }

    #[test]
    fn onboarding_paints_its_own_page_and_no_session() {
        let mut app = app_with(Connections::default());
        app.session.update(SessionMessage::ShowError {
            error: "SESSION-MARKER".into(),
        });
        // The page arrives by sweeping in, so the test reads it once it has landed.
        app.welcome.settle();

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| app.view(frame, frame.area()))
            .unwrap();
        let screen: String = (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(screen.contains("Press any key to continue"), "{screen}");
        assert!(
            !screen.contains("SESSION-MARKER"),
            "the session is not painted under onboarding"
        );
    }

    /// The `/screensaver` scene is the onboarding title's artwork over a live
    /// session, so it is raised and dismissed rather than paged through.
    #[test]
    fn the_screensaver_command_raises_the_scene_over_the_session() {
        let mut app = app_with(connected());
        active_session(&mut app);

        app.run_command(CommandAction::Screensaver, None);
        assert!(matches!(app.overlay, Overlay::Screensaver));
        assert!(app.screensaver.is_open());

        // Any key press dismisses it: the session takes the screen back, with
        // nothing about the detour left behind.
        let key =
            termina::event::KeyEvent::new(KeyCode::Char('q'), termina::event::Modifiers::NONE);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(key)))
            .expect("the scene maps the key");
        app.update(msg);
        assert!(!app.screensaver.is_open());
        assert!(matches!(app.overlay, Overlay::None));
        assert!(
            app.session.session_id.is_some(),
            "the scene does not disturb the session"
        );
    }

    #[test]
    fn ctrl_c_over_the_scene_asks_to_quit_and_cancel_returns_to_it() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.run_command(CommandAction::Screensaver, None);

        let ctrl_c =
            termina::event::KeyEvent::new(KeyCode::Char('c'), termina::event::Modifiers::CONTROL);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(ctrl_c)))
            .expect("the scene maps Ctrl+C");
        app.update(msg);
        assert!(app.confirm_quit.open, "Ctrl+C opens the quit prompt");
        assert!(matches!(app.overlay, Overlay::ConfirmQuit));
        assert!(app.screensaver.is_open(), "the scene stays up underneath");

        app.update(AppMessage::CancelQuit);
        assert!(
            matches!(app.overlay, Overlay::Screensaver),
            "cancelling lands back on the scene, not in the session"
        );
        assert!(app.screensaver.is_open());
    }

    /// The scene sweeps in over the session — the plate with it — and stands on its
    /// own page once it has landed. What `App::view` paints under it while it
    /// arrives is the screen the wipe has to cover; with the page down there is
    /// nothing left to cover, so the session stops repainting.
    #[test]
    fn the_scene_wipes_the_session_away_as_it_sweeps_in() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.session.update(SessionMessage::ShowError {
            error: "SESSION-MARKER".into(),
        });

        let screen = |app: &App| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            terminal
                .draw(|frame| app.view(frame, frame.area()))
                .unwrap();
            (0..24)
                .map(|y| {
                    (0..80)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let session = screen(&app);
        assert!(
            session.contains("SESSION-MARKER"),
            "the session is on screen before the scene goes up: {session}"
        );

        app.run_command(CommandAction::Screensaver, None);
        // Held at the start of its entrance: the phase is otherwise the wall clock's
        // to pick.
        app.screensaver.hold_at_start();
        let sweeping = screen(&app);
        assert!(
            sweeping.contains("SESSION-MARKER"),
            "the scene arrives over the session, so what it covers is still there: {sweeping}"
        );
        assert!(
            !sweeping.contains("Press any key to exit"),
            "and has not reached the page's own caption yet: {sweeping}"
        );

        app.screensaver.settle();
        let settled = screen(&app);
        assert!(settled.contains("Press any key to exit"), "{settled}");
        assert!(
            !settled.contains("SESSION-MARKER"),
            "and the session is gone once the page has landed: {settled}"
        );
    }

    /// A terminal on the other side of light and dark from the theme would show
    /// through every cell the page leaves unpainted, so what is left of the
    /// terminal once the page has painted takes the cover: with the two
    /// disagreeing nothing on screen is left to the terminal, and with them
    /// agreeing nothing is covered.
    #[test]
    fn the_session_page_is_covered_when_the_terminal_and_the_theme_disagree() {
        let mut app = app_with(connected());
        active_session(&mut app);

        // What the view painted, read off the frame's own buffer (the backend's
        // lacks the tail of every wide symbol: the diff skips those cells).
        let painted = |app: &App| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            let mut painted = None;
            terminal
                .draw(|frame| {
                    app.view(frame, frame.area());
                    painted = Some(frame.buffer_mut().clone());
                })
                .unwrap();
            painted.expect("the frame painted")
        };
        let unpainted = |buffer: &Buffer| {
            buffer
                .content()
                .iter()
                .filter(|cell| cell.bg == Color::Reset)
                .count()
        };

        let covered = {
            let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (255, 255, 255));
            assert!(
                theme::session_cover().is_some(),
                "the dark page under a light terminal takes a cover"
            );
            unpainted(&painted(&app))
        };
        assert_eq!(covered, 0, "the cover reaches every cell of the page");

        let uncovered = {
            let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (12, 12, 14));
            assert_eq!(
                theme::session_cover(),
                None,
                "an agreeing terminal needs no cover"
            );
            unpainted(&painted(&app))
        };
        assert!(
            uncovered > 0,
            "and the page's gaps stay the terminal's: {uncovered}"
        );
    }

    /// Onboarding owns the whole screen and paints nothing beside its own page,
    /// so a scene raised over it would never reach the terminal.
    #[test]
    fn the_scene_is_never_raised_over_onboarding() {
        let mut app = app_with(Connections::default());
        assert!(app.welcome.open, "no providers: onboarding is running");

        app.run_command(CommandAction::Screensaver, None);
        assert!(!app.screensaver.is_open());
        assert!(matches!(app.overlay, Overlay::Welcome));
    }

    #[tokio::test]
    async fn ctrl_t_maps_to_cycle_variant_and_sends_the_command() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        let key =
            termina::event::KeyEvent::new(KeyCode::Char('t'), termina::event::Modifiers::CONTROL);
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(key))),
            Some(AppMessage::CycleModelVariant)
        ));
        app.update(AppMessage::CycleModelVariant);
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::CycleVariant
        ));
    }

    #[test]
    fn ctrl_m_opens_the_command_menu() {
        let mut app = app_with(connected());
        active_session(&mut app);
        let key =
            termina::event::KeyEvent::new(KeyCode::Char('m'), termina::event::Modifiers::CONTROL);
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(key))),
            Some(AppMessage::OpenCommandMenu)
        ));
        app.update(AppMessage::OpenCommandMenu);
        assert!(app.command_menu.open, "the menu opens");
        assert!(matches!(app.overlay, Overlay::CommandMenu));
    }

    #[test]
    fn resized_tracks_sidebar_width_for_toggle() {
        let mut app = app_with(connected());
        assert!(!app.session.sidebar.collapsed_at(200), "wide default");
        app.update(AppMessage::Resized { rows: 24, cols: 50 });
        assert!(app.session.sidebar.collapsed_at(50), "narrow auto-collapse");
        app.update(AppMessage::Session(SessionMessage::Sidebar(
            SidebarMessage::Toggle,
        )));
        assert!(
            !app.session.sidebar.collapsed_at(50),
            "toggle expands on the narrow screen"
        );
        assert!(
            !app.session.sidebar.collapsed_at(200),
            "manual override sticks across widths"
        );
    }

    #[test]
    fn provider_popup_scrolls_only_once_the_highlight_leaves_the_page() {
        let mut app = app_with(Connections::default());
        // The ordinary popup flow, not the onboarding page: onboarding fills
        // the viewport, so its list is a different height.
        app.welcome.close();
        let area = Rect::new(0, 0, 120, 40);
        let viewport = usize::from(
            add_provider_list_height(area, AddProviderStage::Select, false)
                .expect("room for a list"),
        );
        let providers: Vec<_> = shuvarie_core::catalog::providers()
            .into_iter()
            .take(viewport + 4)
            .collect();
        assert!(
            providers.len() > viewport + 1,
            "the embedded catalog must overflow the dialog: {} providers",
            providers.len()
        );
        // Show the online source, so the snapshot below is the whole list and
        // the test knows exactly how long it is.
        app.registries.entries.insert(
            shuvarie_core::catalog::SELUNE_REGISTRY.to_string(),
            shuvarie_core::RegistryEntry {
                remote_first: true,
                ..Default::default()
            },
        );
        app.open_add_provider();
        // The render loop's per-frame sync, standing in for the SIGWINCH event
        // a freshly opened popup never saw.
        app.set_viewport(area);
        app.update(AppMessage::RegistryLoaded {
            registry: shuvarie_core::catalog::SELUNE_REGISTRY.to_string(),
            providers,
        });

        // Walking down, the highlight stays inside the page until it reaches
        // the last visible row...
        for _ in 0..viewport - 2 {
            app.update(AppMessage::AddProvider(AddProviderMessage::Next));
            let form = app.add_provider_form.as_ref().unwrap();
            assert_eq!(form.offset, 0, "the highlight is still on the first page");
        }
        assert_eq!(
            app.add_provider_form.as_ref().unwrap().selected,
            viewport - 1,
            "the highlight reached the last row of the first page"
        );

        // ...and the next step scrolls the list on by one row instead of
        // pinning the highlight to the bottom of a stale page.
        app.update(AppMessage::AddProvider(AddProviderMessage::Next));
        let form = app.add_provider_form.as_ref().unwrap();
        assert_eq!((form.selected, form.offset), (viewport, 1));
    }

    #[test]
    fn todo_command_opens_the_popup_and_escape_closes_it() {
        let (mut app, _rx) = app_with_rx(connected());
        active_session(&mut app);
        app.session
            .update(SessionMessage::Chat(ChatMessage::ToolFinished {
                name: "todo".into(),
                ok: true,
                output: "Todos (0/2 done)\n  #1 [ ] plan it\n  #2 [~] write tests".into(),
                parent: None,
                file_change: None,
                streams: None,
                duration_ms: 0,
                call_id: None,
            }));

        app.run_command(CommandAction::OpenTodos, None);
        assert!(matches!(app.overlay, Overlay::Todos));
        assert!(
            app.todo_popup.open,
            "the popup snapshots the session's list"
        );

        let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(key)))
            .expect("the overlay captures the key");
        assert!(matches!(msg, AppMessage::Todos(TodoMessage::Close)));
        app.update(msg);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(!app.todo_popup.open);
    }

    #[test]
    fn peak_table_command_opens_the_popup_and_escape_closes_it() {
        let (scheduled, model) = scheduled_model();
        let (mut app, _rx) = app_with_rx(connection_on(&scheduled, &model));
        active_session(&mut app);

        app.run_command(CommandAction::PeakTable, None);
        assert!(matches!(app.overlay, Overlay::PeakTable));
        assert!(app.peak_table.open, "the popup snapshots the schedule");

        // `t` switches the clock the time columns are rendered in; the popup
        // keeps its windows across the switch.
        let key =
            termina::event::KeyEvent::new(KeyCode::Char('t'), termina::event::Modifiers::NONE);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(key)))
            .expect("the overlay captures the key");
        assert!(matches!(
            msg,
            AppMessage::PeakTable(PeakTableMessage::CycleZone)
        ));
        app.update(msg);
        assert_eq!(app.peak_table.zone(), crate::tui::peak_table::PeakZone::Utc);
        assert!(matches!(app.overlay, Overlay::PeakTable), "still open");

        let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(key)))
            .expect("the overlay captures the key");
        assert!(matches!(
            msg,
            AppMessage::PeakTable(PeakTableMessage::Close)
        ));
        app.update(msg);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(!app.peak_table.open);
    }

    #[test]
    fn peak_table_command_without_a_schedule_reports_why() {
        let (mut app, _rx) = app_with_rx(connected());
        active_session(&mut app);

        // Anthropic declares no peak windows, so the command is unavailable —
        // but typing it by hand must say so instead of opening an empty table.
        app.run_command(CommandAction::PeakTable, None);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(!app.peak_table.open);
        assert_eq!(
            app.session.error.as_deref(),
            Some("the active model has no peak/off-peak pricing")
        );
    }

    #[test]
    fn peak_table_is_offered_only_while_a_schedule_applies() {
        let (mut app, _rx) = app_with_rx(connected());
        active_session(&mut app);
        app.update(AppMessage::OpenCommandMenu);
        assert!(
            !app.command_menu.available(CommandAction::PeakTable),
            "no schedule, no table to show"
        );

        let (scheduled, model) = scheduled_model();
        let (mut app, _rx) = app_with_rx(connection_on(&scheduled, &model));
        active_session(&mut app);
        app.update(AppMessage::OpenCommandMenu);
        assert!(app.command_menu.available(CommandAction::PeakTable));
    }

    #[test]
    fn images_command_opens_the_media_viewer() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        // No images: the command is a no-op (the session shows a status
        // notice — covered at the session level).
        app.run_command(CommandAction::Images, None);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(rx.try_recv().is_err(), "nothing sent without images");
        // TurnStarted delivers a turn with an image; the command now opens
        // the viewer on the session's most recent image.
        app.session.update(SessionMessage::TurnStarted {
            content: "hi".into(),
            attachments: vec![shuvarie_llm::Attachment {
                kind: shuvarie_llm::AttachmentKind::Image,
                name: "shot.png".into(),
                media_type: "image/png".into(),
                size: 2048,
                sha256: "sha_x".into(),
            }],
            steered: false,
        });
        app.run_command(CommandAction::Images, None);
        assert!(matches!(app.overlay, Overlay::MediaViewer));
        assert!(app.media_view.is_open());
        assert!(
            matches!(
                rx.try_recv().unwrap(),
                shuvarie_core::Command::LoadAttachmentMedia { .. }
            ),
            "the viewer fetches the image's bytes"
        );
    }

    /// The hint bar shows the session's error in place of its key hints;
    /// `/clearerr` is the way back to the hints, and it drops nothing else.
    #[test]
    fn the_clearerr_command_dismisses_the_hint_bar_error() {
        let (mut app, _rx) = app_with_rx(connected());
        active_session(&mut app);
        app.session.update(SessionMessage::ShowError {
            error: "ERR-MARKER".into(),
        });
        app.session.update(SessionMessage::ShowStatus {
            status: "STATUS-MARKER".into(),
        });

        let painted = |app: &App| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
            terminal
                .draw(|frame| app.view(frame, frame.area()))
                .unwrap();
            (0..30)
                .map(|y| {
                    (0..120)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let screen = painted(&app);
        assert!(screen.contains("ERR-MARKER"), "{screen}");
        assert!(
            !screen.contains(hint_label("Ctrl+M").as_ref()),
            "the error replaces the key hints: {screen}"
        );

        // Typed like any other slash command.
        for ch in "/clearerr".chars() {
            app.update(AppMessage::Session(SessionMessage::Text(
                TextAreaMessage::Input(ch),
            )));
        }
        app.update(AppMessage::Session(SessionMessage::Text(
            TextAreaMessage::Submit,
        )));

        assert!(app.session.error.is_none(), "the error is dismissed");
        let screen = painted(&app);
        assert!(!screen.contains("ERR-MARKER"), "{screen}");
        assert!(
            screen.contains(hint_label("Ctrl+M").as_ref()),
            "the key hints are back: {screen}"
        );
        assert!(
            screen.contains("STATUS-MARKER"),
            "the status row is left alone: {screen}"
        );
    }

    #[tokio::test]
    async fn attach_command_opens_the_finder_and_asks_core_for_a_ranking() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        // Argless (the Ctrl+M menu launch): the dialog opens centred over the
        // workspace root — sent absolute, so the core indexes exactly that
        // tree — and its first ranking request leaves immediately.
        let workspace = app.attach_roots().workspace;
        app.run_command(CommandAction::Attach, None);
        assert!(matches!(app.overlay, Overlay::Attach));
        assert!(app.attach.open);
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SearchAttachments { token: 0, dir: Some(ref dir), ref query }
                if Path::new(dir) == workspace && query.is_empty()
        ));
        // Its reply fills the list; Enter attaches the highlighted file to the
        // composer's pending strip, closes the dialog, and probes the new chip.
        app.update(AppMessage::Attach(AttachMessage::Candidates {
            token: 0,
            items: vec!["docs/plan.pdf".into()],
            error: None,
        }));
        app.update(AppMessage::Attach(AttachMessage::Accept));
        assert!(!app.attach.open);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::ProbeAttachments { paths, .. }
                if paths == vec!["docs/plan.pdf".to_string()]
        ));
        // The chip is the composer's, and the prompt sends it.
        assert_eq!(
            app.session.pending_paths(),
            vec!["docs/plan.pdf".to_string()]
        );
        // `/attach <dir>` searches that directory instead of the root.
        app.run_command(CommandAction::Attach, Some("docs".into()));
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SearchAttachments { dir: Some(ref dir), .. }
                if Path::new(dir) == workspace.join("docs")
        ));
        // Escape closes without attaching anything.
        app.update(AppMessage::Attach(AttachMessage::Close));
        assert!(!app.attach.open);
        assert!(matches!(app.overlay, Overlay::None));
    }

    #[tokio::test]
    async fn typing_in_the_attach_dialog_reranks_through_the_core() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.run_command(CommandAction::Attach, None);
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SearchAttachments { token: 0, .. }
        ));
        // A keystroke is a new query: the dialog asks core to re-rank it, which
        // is what makes the one-character query a real search.
        app.update(AppMessage::Attach(AttachMessage::Input('z')));
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SearchAttachments { token: 1, query, .. } if query == "z"
        ));
        // The answer is the list; no further request is owed for that query.
        app.update(AppMessage::Attach(AttachMessage::Candidates {
            token: 1,
            items: vec!["zeta.md".into()],
            error: None,
        }));
        assert!(rx.try_recv().is_err(), "the query is answered");
        app.close_overlay();
        assert!(!app.attach.open);
    }

    #[tokio::test]
    async fn ctrl_d_opens_the_directory_prompt_and_reroots_the_picker() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.run_command(CommandAction::Attach, None);
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SearchAttachments { token: 0, .. }
        ));
        // Ctrl+D opens the prompt over the picker, prefilled with the current
        // root, and the picker keeps its keys until the prompt is answered.
        let ctrl_d =
            termina::event::KeyEvent::new(KeyCode::Char('d'), termina::event::Modifiers::CONTROL);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(ctrl_d)))
            .expect("the dialog maps Ctrl+D");
        assert!(matches!(msg, AppMessage::Attach(AttachMessage::EditDir)));
        app.update(msg);
        assert!(matches!(app.overlay, Overlay::AttachDir));
        assert!(app.attach_dir.open);
        assert_eq!(app.attach_dir.buffer.value, ".", "prefilled with the root");
        // The prompt asks the core for hints on the text it opened with.
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::ListDirectories { token: 0, ref path } if path == "."
        ));
        // Keys now edit the prompt, not the picker.
        let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(key))),
            Some(AppMessage::AttachDir(DirPromptMessage::Cancel))
        ));
        // Escape goes back to the still-open picker without re-ranking.
        app.update(AppMessage::AttachDir(DirPromptMessage::Cancel));
        assert!(matches!(app.overlay, Overlay::Attach));
        assert!(!app.attach_dir.open);
        assert!(rx.try_recv().is_err(), "the root did not change");
        // A new directory is re-ranked straight away.
        app.update(AppMessage::Attach(AttachMessage::EditDir));
        app.attach_dir.buffer.set(&dir.path().to_string_lossy());
        app.update(AppMessage::AttachDir(DirPromptMessage::Submit));
        assert!(matches!(app.overlay, Overlay::Attach), "back to the picker");
        assert!(!app.attach_dir.open);
        // The reopened prompt asked for hints on its own prefill first; the
        // re-ranking request follows it.
        let sent = take_commands(&mut rx);
        assert!(
            sent.iter()
                .any(|cmd| matches!(cmd, shuvarie_core::Command::ListDirectories { .. })),
            "the prompt hints on open"
        );
        assert!(matches!(
            sent.last(),
            Some(shuvarie_core::Command::SearchAttachments { dir: Some(searched), query, .. })
                if Path::new(searched) == dir.path() && query.is_empty()
        ));
        // A path that is not a directory keeps the prompt open with the reason.
        app.update(AppMessage::Attach(AttachMessage::EditDir));
        app.attach_dir.buffer.set("definitely-not-a-directory-xyz");
        app.update(AppMessage::AttachDir(DirPromptMessage::Submit));
        assert!(matches!(app.overlay, Overlay::AttachDir));
        assert!(app.attach_dir.open);
        assert!(
            app.attach_dir
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("not a directory:")),
            "{:?}",
            app.attach_dir.error
        );
        // The refused text still asks for hints (typing always does), but the
        // picker is never re-rooted onto a path that is not a directory.
        let sent = take_commands(&mut rx);
        assert!(
            sent.iter()
                .all(|cmd| matches!(cmd, shuvarie_core::Command::ListDirectories { .. })),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn the_directory_prompt_hints_and_completes_paths() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::create_dir(root.join("docs-old")).unwrap();
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.open_attach_finder(Some(root.to_string_lossy().into_owned()));
        rx.try_recv().expect("the picker's ranking request");
        app.update(AppMessage::Attach(AttachMessage::EditDir));
        assert!(matches!(app.overlay, Overlay::AttachDir));
        // The prompt's opening hint request is answered by the core.
        rx.try_recv().expect("the prompt's hint request");
        // Typing a partial path asks the core for its completions.
        let typed = format!("{}/doc", root.to_string_lossy());
        app.attach_dir.buffer.set(&typed);
        app.update(AppMessage::AttachDir(DirPromptMessage::Next));
        let token = match take_commands(&mut rx).pop() {
            Some(shuvarie_core::Command::ListDirectories { token, path }) => {
                assert_eq!(path, typed, "the typed text travels as-is");
                token
            }
            other => panic!("expected a directory hint request: {other:?}"),
        };
        app.update(AppMessage::AttachDir(DirPromptMessage::Hints {
            token,
            items: vec![
                format!("{}/docs", root.to_string_lossy()),
                format!("{}/docs-old", root.to_string_lossy()),
            ],
        }));
        // Tab completes the highlighted hint into the input line.
        app.update(AppMessage::AttachDir(DirPromptMessage::AcceptHint));
        assert_eq!(
            app.attach_dir.buffer.value,
            format!("{}/docs", root.to_string_lossy())
        );
        // Enter accepts it: the picker re-roots at the completed directory.
        app.update(AppMessage::AttachDir(DirPromptMessage::Submit));
        assert!(matches!(app.overlay, Overlay::Attach));
        let sent = take_commands(&mut rx);
        assert!(matches!(
            sent.last(),
            Some(shuvarie_core::Command::SearchAttachments { dir, .. })
                if dir.as_deref() == Some(format!("{}/docs", root.to_string_lossy()).as_str())
        ));
    }

    #[tokio::test]
    async fn manage_attachments_adds_reorders_and_removes_strip_rows() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        for path in ["docs/plan.pdf", "shots/ui.png"] {
            app.update(AppMessage::Session(SessionMessage::Attach {
                path: path.into(),
            }));
        }
        take_commands(&mut rx);
        // `/manage-attachments` opens a dialog over the strip rather than a
        // picker: nothing is sent, and the chips stay where they are.
        app.run_command(CommandAction::ManageAttachments, None);
        assert!(matches!(app.overlay, Overlay::ManageAttachments));
        assert!(app.manage_attachments.open);
        assert_eq!(
            app.session.pending_paths(),
            vec!["docs/plan.pdf".to_string(), "shots/ui.png".to_string()]
        );
        assert!(take_commands(&mut rx).is_empty());
        // Ctrl+A is `/attach` from inside the dialog: the same finder, stacked
        // over a dialog that stays open underneath.
        let ctrl_a =
            termina::event::KeyEvent::new(KeyCode::Char('a'), termina::event::Modifiers::CONTROL);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(ctrl_a)))
            .expect("the dialog maps Ctrl+A");
        assert!(matches!(
            msg,
            AppMessage::ManageAttachments(ManageAttachmentsMessage::Add)
        ));
        app.update(msg);
        assert!(matches!(app.overlay, Overlay::Attach));
        assert!(
            app.manage_attachments.open,
            "the dialog survives the detour"
        );
        assert!(matches!(
            take_commands(&mut rx).last(),
            Some(shuvarie_core::Command::SearchAttachments { .. })
        ));
        // The pick appends to the strip and returns to the dialog, which probes
        // the longer set.
        app.update(AppMessage::Attach(AttachMessage::Candidates {
            token: 0,
            items: vec!["notes.md".into()],
            error: None,
        }));
        app.update(AppMessage::Attach(AttachMessage::Accept));
        assert!(matches!(app.overlay, Overlay::ManageAttachments));
        assert!(!app.attach.open);
        assert_eq!(
            app.session.pending_paths(),
            vec![
                "docs/plan.pdf".to_string(),
                "shots/ui.png".to_string(),
                "notes.md".to_string()
            ]
        );
        assert!(matches!(
            take_commands(&mut rx).last(),
            Some(shuvarie_core::Command::ProbeAttachments { paths, .. }) if paths.len() == 3
        ));
        // Escape from the finder steps back to the dialog too, without adding.
        app.update(AppMessage::ManageAttachments(ManageAttachmentsMessage::Add));
        assert!(matches!(app.overlay, Overlay::Attach));
        app.update(AppMessage::Attach(AttachMessage::Close));
        assert!(matches!(app.overlay, Overlay::ManageAttachments));
        assert_eq!(app.session.pending_paths().len(), 3);
        // Ctrl+Up moves the highlighted row up, and the cursor rides with it.
        app.update(AppMessage::ManageAttachments(
            ManageAttachmentsMessage::Next,
        ));
        let ctrl_up =
            termina::event::KeyEvent::new(KeyCode::Up, termina::event::Modifiers::CONTROL);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(ctrl_up)))
            .expect("the dialog maps Ctrl+Up");
        app.update(msg);
        assert_eq!(
            app.session.pending_paths(),
            vec![
                "shots/ui.png".to_string(),
                "docs/plan.pdf".to_string(),
                "notes.md".to_string()
            ]
        );
        assert!(matches!(
            take_commands(&mut rx).last(),
            Some(shuvarie_core::Command::ProbeAttachments { paths, .. })
                if paths.first().is_some_and(|path| path == "shots/ui.png")
        ));
        // Delete drops the highlighted row.
        app.update(AppMessage::ManageAttachments(
            ManageAttachmentsMessage::Remove,
        ));
        assert_eq!(
            app.session.pending_paths(),
            vec!["docs/plan.pdf".to_string(), "notes.md".to_string()]
        );
        take_commands(&mut rx);
        // Closing leaves the edited strip behind for the next prompt.
        app.update(AppMessage::ManageAttachments(
            ManageAttachmentsMessage::Close,
        ));
        assert!(matches!(app.overlay, Overlay::None));
        assert!(!app.manage_attachments.open);
        assert_eq!(
            app.session.pending_paths(),
            vec!["docs/plan.pdf".to_string(), "notes.md".to_string()]
        );
    }

    #[test]
    fn the_manage_dialog_paints_the_strip_over_the_composer() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.update(AppMessage::Session(SessionMessage::Attach {
            path: "docs/plan.pdf".into(),
        }));
        app.run_command(CommandAction::ManageAttachments, None);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| app.view(frame, frame.area()))
            .unwrap();
        let screen: String = (0..30)
            .map(|y| {
                (0..100)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(screen.contains("Attachments (1)"), "{screen}");
        // The row is the composer's own chip, painted by the composer's strip
        // (a dropped path is labelled by its file name).
        assert!(screen.contains("plan.pdf"), "{screen}");
        assert!(screen.contains(hint_label("Ctrl+A").as_ref()), "{screen}");
        assert!(screen.contains("remove"), "{screen}");
    }

    #[tokio::test]
    async fn title_command_with_args_sends_set_title() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.run_command(CommandAction::EditTitle, Some("New name".into()));
        let cmd = rx.recv().await.unwrap();
        assert!(matches!(
            cmd,
            shuvarie_core::Command::SetTitle { ref title } if title == "New name"
        ));
    }

    #[test]
    fn title_command_without_args_opens_popup_prefilled() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.session.session_title = Some("Old title".into());
        app.run_command(CommandAction::EditTitle, None);
        assert!(matches!(app.overlay, Overlay::TitleEdit));
        assert!(app.title_popup.open);
        assert_eq!(app.title_popup.buffer.value, "Old title");
        assert!(rx.try_recv().is_err(), "no command sent until submit");
    }

    #[tokio::test]
    async fn title_popup_submit_sends_set_title_and_closes() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.session.session_title = Some("Old title".into());
        app.run_command(CommandAction::EditTitle, None);
        app.update(AppMessage::TitlePopup(TitleMessage::Input('!')));
        app.update(AppMessage::TitlePopup(TitleMessage::Submit));
        assert!(!app.title_popup.open);
        assert!(matches!(app.overlay, Overlay::None));
        let cmd = rx.recv().await.unwrap();
        assert!(matches!(
            cmd,
            shuvarie_core::Command::SetTitle { ref title } if title == "Old title!"
        ));
    }

    #[test]
    fn title_command_without_session_shows_error() {
        let (mut app, mut rx) = app_with_rx(connected());
        app.welcome.close();
        app.overlay = Overlay::None;
        app.run_command(CommandAction::EditTitle, None);
        assert!(matches!(app.overlay, Overlay::None), "popup stays closed");
        assert!(!app.title_popup.open);
        assert!(app.session.error.is_some(), "error is shown");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn title_edit_overlay_captures_keys() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.session.session_title = Some("Old".into());
        app.run_command(CommandAction::EditTitle, None);
        let key =
            termina::event::KeyEvent::new(KeyCode::Char('z'), termina::event::Modifiers::NONE);
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(key))),
            Some(AppMessage::TitlePopup(TitleMessage::Input('z')))
        ));
        app.update(AppMessage::TitlePopup(TitleMessage::Input('z')));
        app.update(AppMessage::TitlePopup(TitleMessage::Submit));
        assert!(!app.title_popup.open);
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SetTitle { ref title } if title == "Oldz"
        ));
        // The header only moves when the core echoes the change back.
        assert_eq!(app.session.session_title.as_deref(), Some("Old"));
        app.update(AppMessage::SessionTitleChanged {
            id: app.session.session_id.unwrap(),
            title: "Oldz".into(),
        });
        assert_eq!(app.session.session_title.as_deref(), Some("Oldz"));
    }

    #[test]
    fn session_title_changed_event_updates_header() {
        let mut app = app_with(connected());
        active_session(&mut app);
        app.session.session_title = Some("Before".into());
        app.update(AppMessage::SessionTitleChanged {
            id: app.session.session_id.unwrap(),
            title: "After".into(),
        });
        assert_eq!(app.session.session_title.as_deref(), Some("After"));
    }

    /// A failed background title draft lands in the status bar (not the error
    /// banner): the session keeps its title and the row carries the message.
    #[test]
    fn title_error_event_shows_in_the_status_bar() {
        let mut app = app_with(connected());
        active_session(&mut app);
        let tab = app.tabs[app.active_index()].id;
        let msg = app
            .map_core_event(
                tab,
                CoreEvent::TitleError {
                    error: "title failed: HTTP 401".into(),
                },
            )
            .expect("title error maps to a message");
        app.update(msg);
        let status = app.session.status.as_deref().unwrap_or_default();
        assert!(status.contains("HTTP 401"), "status bar: {status:?}");
        assert!(app.session.error.is_none(), "not the error banner");
    }

    #[test]
    fn scenes_loaded_opens_the_warning_popup_on_conflicts() {
        let mut app = app_with(connected());
        app.update(AppMessage::ScenesLoaded {
            scenes: vec![shuvarie_core::scenes::SceneListEntry {
                id: Some("Plan".into()),
                name: "Plan".into(),
                description: None,
                switchable: true,
            }],
            default: None,
            warnings: vec!["scene `Plan` is defined multiple times".into()],
        });
        assert_eq!(app.scene_entries.len(), 1);
        assert!(app.warning.open, "the conflict warning surfaces as a popup");
    }

    #[test]
    fn scenes_loaded_without_warnings_keeps_the_popup_closed() {
        let mut app = app_with(connected());
        app.update(AppMessage::ScenesLoaded {
            scenes: Vec::new(),
            default: None,
            warnings: Vec::new(),
        });
        assert!(!app.warning.open);
        assert!(app.scene_entries.is_empty());
    }

    fn connected_variant() -> Connections {
        let mut connections = Connections::default();
        let provider = shuvarie_core::ProviderConfig::new("Ollama Cloud", "ollama", None, None)
            .with_catalog(Some("ollama-cloud"));
        connections
            .providers
            .insert("ollama-cloud".into(), provider);
        connections.active = Some(shuvarie_core::Active {
            provider: "ollama-cloud".into(),
            model: Some("glm-5.3-flash".into()),
            variant: None,
        });
        connections
    }

    #[test]
    fn catalog_variants_resolves_the_tagged_ollama_cloud_model() {
        let declared = catalog_model_variants("ollama-cloud", "glm-5.3-flash");
        assert!(
            !declared.is_empty(),
            "the fixture model must declare variants"
        );
        assert_eq!(catalog_variants(&connected_variant()), Some(declared));
    }

    #[test]
    fn catalog_variants_is_none_for_a_model_without_variants() {
        let mut connections = connected();
        connections.active.as_mut().unwrap().model =
            Some(catalog_model_without_variants("anthropic"));
        assert_eq!(catalog_variants(&connections), None);
        assert_eq!(catalog_variants(&Connections::default()), None);
    }

    #[tokio::test]
    async fn variant_command_with_a_valid_argument_sends_select_variant() {
        let variants = catalog_model_variants("ollama-cloud", "glm-5.3-flash");
        let pick = variants
            .last()
            .expect("the fixture model must declare variants")
            .clone();
        let (mut app, mut rx) = app_with_rx(connected_variant());
        active_session(&mut app);
        app.run_command(CommandAction::OpenVariantPicker, Some(pick.to_uppercase()));
        assert!(matches!(app.overlay, Overlay::None), "no popup opens");
        let cmd = rx.recv().await.unwrap();
        assert!(
            matches!(
                cmd,
                shuvarie_core::Command::SelectVariant {
                    variant: Some(ref v)
                } if v == &pick
            ),
            "the canonical casing is sent"
        );
    }

    #[tokio::test]
    async fn variant_command_default_argument_clears_the_variant() {
        let (mut app, mut rx) = app_with_rx(connected_variant());
        active_session(&mut app);
        app.run_command(CommandAction::OpenVariantPicker, Some("Default".into()));
        let cmd = rx.recv().await.unwrap();
        assert!(matches!(
            cmd,
            shuvarie_core::Command::SelectVariant { variant: None }
        ));
    }

    #[test]
    fn variant_command_with_an_invalid_argument_shows_an_error() {
        let variants = catalog_model_variants("ollama-cloud", "glm-5.3-flash");
        let (mut app, mut rx) = app_with_rx(connected_variant());
        active_session(&mut app);
        app.run_command(CommandAction::OpenVariantPicker, Some("bogus".into()));
        assert!(app.session.error.is_some(), "an error is shown");
        let error = app.session.error.unwrap();
        let accepted = format!(
            "available: {}, {}",
            variant::DEFAULT_VARIANT,
            variants.join(", ")
        );
        assert!(
            error.contains("unknown variant `bogus`") && error.contains(&accepted),
            "the error names the accepted values: {error}"
        );
        assert!(
            rx.try_recv().is_err(),
            "nothing is sent for an invalid pick"
        );
    }

    #[test]
    fn variant_command_without_argument_opens_the_selector() {
        let variants = catalog_model_variants("ollama-cloud", "glm-5.3-flash");
        let current = variants
            .last()
            .expect("the fixture model must declare variants")
            .clone();
        let (mut app, mut rx) = app_with_rx(connected_variant());
        active_session(&mut app);
        app.ctx.connections.active.as_mut().unwrap().variant = Some(current.clone());
        app.run_command(CommandAction::OpenVariantPicker, None);
        assert!(matches!(app.overlay, Overlay::Variant));
        assert!(app.variant_picker.open);
        // Row 0 is the unset default, then the declared variants in order.
        let preselected = 1 + variants
            .iter()
            .position(|v| v == &current)
            .expect("the current pick must be a declared variant");
        assert_eq!(
            app.variant_picker.selected, preselected,
            "the current pick is preselected"
        );
        assert!(rx.try_recv().is_err(), "no command until Enter");
    }

    #[test]
    fn variant_command_on_a_model_without_variants_shows_an_error() {
        let mut connections = connected();
        let model = catalog_model_without_variants("anthropic");
        connections.active.as_mut().unwrap().model = Some(model.clone());
        let (mut app, mut rx) = app_with_rx(connections);
        active_session(&mut app);
        app.run_command(CommandAction::OpenVariantPicker, None);
        assert!(matches!(app.overlay, Overlay::None), "no popup opens");
        assert_eq!(
            app.session.error,
            Some(format!("model {model} has no variants"))
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn variant_command_without_a_model_shows_an_error() {
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.welcome.close();
        app.overlay = Overlay::None;
        app.run_command(CommandAction::OpenVariantPicker, Some("high".into()));
        assert_eq!(app.session.error.as_deref(), Some("no active model"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_variant_overlay_captures_keys_and_select_sends_the_pick() {
        let (mut app, mut rx) = app_with_rx(connected_variant());
        active_session(&mut app);
        app.run_command(CommandAction::OpenVariantPicker, None);
        let down = termina::event::KeyEvent::new(
            termina::event::KeyCode::Down,
            termina::event::Modifiers::empty(),
        );
        let enter = termina::event::KeyEvent::new(
            termina::event::KeyCode::Enter,
            termina::event::Modifiers::empty(),
        );
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(down))),
            Some(AppMessage::Variant(variant::VariantMessage::Next))
        ));
        app.update(AppMessage::Variant(variant::VariantMessage::Next));
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(enter))),
            Some(AppMessage::Variant(variant::VariantMessage::Select))
        ));
        app.update(AppMessage::Variant(variant::VariantMessage::Select));
        assert!(matches!(app.overlay, Overlay::None), "the picker closes");
        let cmd = rx.try_recv().unwrap();
        assert!(matches!(
            cmd,
            shuvarie_core::Command::SelectVariant {
                variant: Some(ref v)
            } if v == "low"
        ));
    }

    #[test]
    fn theme_picker_opens_previews_and_restores_on_cancel() {
        let _guard = theme::lock_for_tests();
        let mut app = app_with(Connections::default());
        app.welcome.close();
        let original = theme::current();
        let _restore = PaletteRestore(original);
        // Seed cached sidebar lines so the repaint below is observable.
        app.update(AppMessage::Session(SessionMessage::Sidebar(
            SidebarMessage::SetTodos { done: 1, total: 2 },
        )));
        app.run_command(CommandAction::OpenThemePicker, None);
        assert!(matches!(app.overlay, Overlay::ThemePicker));
        assert!(app.theme_picker.open, "preselected the current theme");
        assert!(app.theme_backup.is_some(), "the palette snapshot is kept");
        let before = fg_bgs(&app);

        // Walking previews the highlighted palette live — both the global
        // palette and the sidebar's cached lines (which only rebuild on
        // messages) flip. Two rows down skips the default row and Faerun's own
        // dark row — the same Faerun-dark palette — and lands on the light one.
        app.update(AppMessage::Theme(ThemePickerMessage::Next));
        app.update(AppMessage::Theme(ThemePickerMessage::Next));
        assert_ne!(app.theme_backup, Some(theme::current()), "preview repaints");
        assert_ne!(fg_bgs(&app), before, "the sidebar repaints during preview");

        // …and closing without a selection restores the palette at open.
        app.update(AppMessage::Theme(ThemePickerMessage::Close));
        assert!(matches!(app.overlay, Overlay::None), "the overlay closes");
        assert_eq!(theme::current(), original);
        assert_eq!(fg_bgs(&app), before, "the sidebar cache is restored");
    }

    #[tokio::test]
    async fn theme_picker_select_persists_the_choice() {
        let _guard = theme::lock_for_tests();
        let original = theme::current();
        let _restore = PaletteRestore(original);
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.welcome.close();
        app.run_command(CommandAction::OpenThemePicker, None);
        assert!(app.theme_picker.open);
        app.update(AppMessage::Theme(ThemePickerMessage::Next));
        app.update(AppMessage::Theme(ThemePickerMessage::Next));
        let previewed = theme::current();
        app.update(AppMessage::Theme(ThemePickerMessage::Select));
        assert!(matches!(app.overlay, Overlay::None), "the picker closes");
        assert!(
            app.theme_backup.is_none(),
            "the snapshot is dropped: keep the preview"
        );
        assert_eq!(theme::current(), previewed, "the previewed palette stays");
        assert_eq!(app.current_theme_pref.as_deref(), Some("Faerun:light"));
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SetUiTheme {
                pref: Some(ref pref)
            } if pref == "Faerun:light"
        ));
    }

    #[tokio::test]
    async fn theme_command_with_an_argument_applies_directly() {
        let _guard = theme::lock_for_tests();
        let original = theme::current();
        let _restore = PaletteRestore(original);
        let (mut app, mut rx) = app_with_rx(Connections::default());
        let expected = app
            .theme_choices
            .iter()
            .find(|choice| choice.pref.as_deref() == Some("Kanagawa:lotus"))
            .expect("the built-in choice")
            .colors;
        app.welcome.close();
        app.overlay = Overlay::None;
        app.run_command(
            CommandAction::OpenThemePicker,
            Some("Kanagawa:lotus".into()),
        );
        assert!(matches!(app.overlay, Overlay::None), "no overlay opens");
        assert_eq!(theme::current(), expected);
        assert_eq!(app.current_theme_pref.as_deref(), Some("Kanagawa:lotus"));
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SetUiTheme {
                pref: Some(ref pref)
            } if pref == "Kanagawa:lotus"
        ));
    }

    #[tokio::test]
    async fn theme_command_default_clears_the_pref() {
        let _guard = theme::lock_for_tests();
        let original = theme::current();
        let _restore = PaletteRestore(original);
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.welcome.close();
        app.overlay = Overlay::None;
        app.run_command(CommandAction::OpenThemePicker, Some("default".into()));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.current_theme_pref, None);
        assert!(matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::SetUiTheme { pref: None }
        ));
    }

    #[test]
    fn theme_command_with_an_unknown_argument_shows_an_error() {
        let _guard = theme::lock_for_tests();
        let original = theme::current();
        let _restore = PaletteRestore(original);
        let (mut app, mut rx) = app_with_rx(Connections::default());
        app.welcome.close();
        app.overlay = Overlay::None;
        app.run_command(CommandAction::OpenThemePicker, Some("Nord".into()));
        assert_eq!(
            app.session.error.as_deref().map(|e| e.contains("Nord")),
            Some(true),
            "the error names the unknown theme"
        );
        assert_eq!(theme::current(), original, "the palette is untouched");
        assert!(rx.try_recv().is_err(), "no command is sent");
    }

    #[test]
    fn terminal_scheme_report_repaints_the_auto_theme_for_the_new_mode() {
        let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (12, 12, 14));
        let mut app = app_with_theme_pref(None);
        // A mode 2031 theme report from a light terminal.
        let report = TermEvent::Csi(Csi::Mode(Mode::ReportTheme(ThemeMode::Light)));
        let msg = app
            .map_event(Event::Terminal(report))
            .expect("the report maps to a message");
        let effect = app.update(msg);
        assert!(
            matches!(effect, Some(AppEffect::QueryBackground)),
            "the exact background is re-queried after a mode report"
        );
        assert_eq!(
            theme::current(),
            shuvarie_core::ThemeColors::faerun_light(),
            "the unset default follows the terminal's mode"
        );
        assert_eq!(
            app.theme_choices[0].colors,
            shuvarie_core::ThemeColors::faerun_light(),
            "the picker's default row follows the mode"
        );

        // The OSC 11 answer refreshes the stored tone and needs no re-query.
        let answer = TermEvent::Osc(Osc::ChangeDynamicColors(
            DynamicColorNumber::TextBackgroundColor,
            vec![ColorOrQuery::Color(termina::style::RgbColor::new(
                248, 244, 235,
            ))],
        ));
        let msg = app.map_event(Event::Terminal(answer)).expect("mapped");
        assert!(
            app.update(msg).is_none(),
            "a background color report sends no query of its own"
        );
        assert_eq!(theme::current(), shuvarie_core::ThemeColors::faerun_light());
    }

    #[test]
    fn terminal_scheme_report_leaves_an_explicit_variant_alone() {
        let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (12, 12, 14));
        let mut app = app_with_theme_pref(Some("Faerun:dark"));
        let report = TermEvent::Csi(Csi::Mode(Mode::ReportTheme(ThemeMode::Light)));
        let msg = app
            .map_event(Event::Terminal(report))
            .expect("the report maps to a message");
        assert!(matches!(app.update(msg), Some(AppEffect::QueryBackground)));
        assert_eq!(
            theme::current(),
            shuvarie_core::ThemeColors::faerun(),
            "an explicit variant keeps its palette"
        );
        assert_eq!(
            app.theme_choices[0].colors,
            shuvarie_core::ThemeColors::faerun_light(),
            "the auto rows still follow the terminal"
        );
    }

    #[test]
    fn terminal_scheme_report_refreshes_an_open_theme_picker() {
        let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (12, 12, 14));
        let mut app = app_with_theme_pref(None);
        app.welcome.close();
        app.run_command(CommandAction::OpenThemePicker, None);
        assert!(app.theme_picker.open);

        let report = TermEvent::Csi(Csi::Mode(Mode::ReportTheme(ThemeMode::Light)));
        let msg = app
            .map_event(Event::Terminal(report))
            .expect("the report maps to a message");
        app.update(msg);
        assert_eq!(
            theme::current(),
            shuvarie_core::ThemeColors::faerun_light(),
            "the auto default repaints to the light palette"
        );
        assert_eq!(
            app.theme_backup,
            Some(shuvarie_core::ThemeColors::faerun_light()),
            "cancel restores the re-resolved palette"
        );
        assert_eq!(
            app.theme_picker.selected().map(|choice| choice.colors),
            Some(shuvarie_core::ThemeColors::faerun_light()),
            "the highlighted default row's swatch follows the mode"
        );

        // Walking previews a row from the refreshed list, and cancel restores
        // the re-resolved palette.
        app.update(AppMessage::Theme(ThemePickerMessage::Next));
        app.update(AppMessage::Theme(ThemePickerMessage::Close));
        assert_eq!(theme::current(), shuvarie_core::ThemeColors::faerun_light());
    }

    struct PaletteRestore(shuvarie_core::ThemeColors);

    impl Drop for PaletteRestore {
        fn drop(&mut self) {
            theme::set(self.0);
        }
    }

    /// (fg, bg) of every cached sidebar span, for repaint assertions.
    fn fg_bgs(app: &App) -> Vec<(Option<Color>, Option<Color>)> {
        app.session
            .sidebar
            .rendered_lines()
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| (s.style.fg, s.style.bg)))
            .collect()
    }

    /// An app with `count` tabs, plus each tab's command receiver in strip
    /// order. The first tab is the one `App::new` builds.
    fn app_with_tabs(
        count: usize,
    ) -> (
        App,
        Vec<tokio::sync::mpsc::Receiver<shuvarie_core::Command>>,
    ) {
        let (mut app, first) = app_with_rx(connected());
        // Past onboarding: keys route to the session, as they do once a provider
        // is configured and the app is running.
        app.welcome.close();
        app.overlay = Overlay::None;
        let mut receivers = vec![first];
        for i in 1..count {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            app.open_tab(PathBuf::from(format!("/workspace/project-{i}")), tx);
            receivers.push(rx);
        }
        (app, receivers)
    }

    #[test]
    fn the_tab_bar_stays_hidden_until_there_is_a_second_tab() {
        let (app, _receivers) = app_with_tabs(1);
        assert!(
            !app.shows_tab_bar(),
            "one tab has nothing to choose between"
        );

        let (app, _receivers) = app_with_tabs(2);
        assert!(app.shows_tab_bar());
    }

    #[test]
    fn switching_parks_one_screen_and_stages_the_other() {
        let (mut app, _receivers) = app_with_tabs(2);
        assert_eq!(app.tabs.len(), 2);
        assert!(
            app.tabs[0].screen.is_none(),
            "the active tab's screen is staged into `session`"
        );
        assert!(app.tabs[1].screen.is_some(), "the others stay parked");

        let second = app.tabs[1].id;
        app.switch_to_position(1);
        assert_eq!(app.active_index(), 1);
        assert!(app.tabs[1].screen.is_none(), "the staging moved over");
        assert!(app.tabs[0].screen.is_some(), "and the first is now parked");
        assert_eq!(second, app.tabs[app.active_index()].id);
    }

    #[test]
    fn each_tab_keeps_its_own_draft_and_session() {
        let (mut app, _receivers) = app_with_tabs(2);
        app.session.session_id = Some(uuid::Uuid::now_v7());
        app.session.input.buffer.set("half-written prompt");
        let first_session = app.session.session_id;

        app.switch_to_position(1);
        assert!(
            app.session.input.is_empty(),
            "the second tab starts on a clean composer"
        );
        assert_eq!(app.session.session_id, None, "and on a fresh session");
        app.session.input.buffer.set("the other agent");

        app.switch_to_position(0);
        assert_eq!(app.session.input.buffer.value, "half-written prompt");
        assert_eq!(app.session.session_id, first_session);

        app.switch_to_position(1);
        assert_eq!(app.session.input.buffer.value, "the other agent");
        assert_eq!(app.session.session_id, None);
    }

    #[test]
    fn cycling_wraps_around_the_strip_and_goto_lands_by_position() {
        let (mut app, _receivers) = app_with_tabs(3);
        assert_eq!(app.active_index(), 0);

        app.update(AppMessage::CycleTab { forward: true });
        assert_eq!(app.active_index(), 1);
        app.update(AppMessage::CycleTab { forward: true });
        app.update(AppMessage::CycleTab { forward: true });
        assert_eq!(app.active_index(), 0, "forward wraps back to the first");
        app.update(AppMessage::CycleTab { forward: false });
        assert_eq!(app.active_index(), 2, "backward wraps to the last");

        app.update(AppMessage::GotoTab { position: 1 });
        assert_eq!(app.active_index(), 1);
        // Out of range is a no-op rather than a panic: `Ctrl+9` on a three-tab
        // strip lands nowhere.
        app.update(AppMessage::GotoTab { position: 8 });
        assert_eq!(app.active_index(), 1);
    }

    #[test]
    fn only_the_active_tab_receives_session_commands() {
        let (mut app, mut receivers) = app_with_tabs(2);
        app.ctx.send(shuvarie_core::Command::Ping);
        assert!(matches!(
            receivers[0].try_recv(),
            Ok(shuvarie_core::Command::Ping)
        ));
        assert!(
            receivers[1].try_recv().is_err(),
            "the background tab's core is not addressed"
        );

        app.switch_to_position(1);
        app.ctx.send(shuvarie_core::Command::Ping);
        assert!(receivers[0].try_recv().is_err());
        assert!(matches!(
            receivers[1].try_recv(),
            Ok(shuvarie_core::Command::Ping)
        ));
    }

    #[test]
    fn a_connection_command_reaches_every_tabs_core() {
        let (mut app, mut receivers) = app_with_tabs(2);
        app.run_command(CommandAction::Reload, None);
        for (index, receiver) in receivers.iter_mut().enumerate() {
            assert!(
                matches!(receiver.try_recv(), Ok(shuvarie_core::Command::Reload)),
                "tab {index} has to reload too: the config is the user's"
            );
        }
    }

    #[test]
    fn the_tab_keys_are_free_when_a_single_tab_is_open() {
        let (app, _receivers) = app_with_tabs(1);
        for code in [KeyCode::Left, KeyCode::Right, KeyCode::Char('2')] {
            let modifiers = if matches!(code, KeyCode::Char(_)) {
                Modifiers::CONTROL
            } else {
                Modifiers::ALT
            };
            let key = termina::event::KeyEvent::new(code, modifiers);
            assert!(
                !matches!(
                    app.map_event(Event::Terminal(TermEvent::Key(key))),
                    Some(AppMessage::CycleTab { .. } | AppMessage::GotoTab { .. })
                ),
                "{code:?} stays with the composer"
            );
        }
    }

    /// A stored session row, for the picker's list.
    fn summary(title: &str) -> shuvarie_core::SessionSummary {
        shuvarie_core::SessionSummary {
            id: uuid::Uuid::now_v7(),
            title: title.to_string(),
            message_count: 1,
            updated_at_epoch_ms: 0,
            in_use: false,
        }
    }

    /// A core event for a tab other than the one on screen: the stream belongs
    /// to the core that produced it, so it fills that tab's screen.
    #[test]
    fn a_background_tabs_event_lands_in_its_own_screen() {
        let (mut app, mut receivers) = app_with_tabs(2);
        assert_eq!(app.active_index(), 0);
        let id = uuid::Uuid::now_v7();
        let second = app.tabs[1].id;

        app.update(AppMessage::for_tab(
            second,
            AppMessage::SessionCreated {
                id,
                title: "second agent".into(),
                scene: None,
            },
        ));

        // The tab that reported it moved, the one on screen did not.
        let parked = app.tabs[1].screen.as_ref().expect("still parked");
        assert_eq!(parked.session_id, Some(id));
        assert_eq!(parked.session_title.as_deref(), Some("second agent"));
        assert_eq!(app.session.session_id, None);
        assert_eq!(app.active_index(), 0, "the user stays where they were");
        // A background tab's session row is not the picker's active one.
        assert_eq!(app.session_picker.active_id, None);

        // ...and the working slots are handed back exactly as they were: the
        // next session command still goes to the tab on screen.
        app.ctx.send(shuvarie_core::Command::Ping);
        assert!(matches!(
            receivers[0].try_recv(),
            Ok(shuvarie_core::Command::Ping)
        ));
        assert!(receivers[1].try_recv().is_err());
    }

    /// The same event for the tab on screen takes the direct path and never
    /// stages anything.
    #[test]
    fn the_active_tabs_event_applies_in_place() {
        let (mut app, _receivers) = app_with_tabs(2);
        let id = uuid::Uuid::now_v7();
        let first = app.tabs[0].id;

        app.update(AppMessage::for_tab(
            first,
            AppMessage::SessionCreated {
                id,
                title: "first agent".into(),
                scene: None,
            },
        ));

        assert_eq!(app.session.session_id, Some(id));
        assert!(app.tabs[0].screen.is_none(), "nothing was parked");
        assert!(app.staged_tab.is_none(), "no tab was staged");
    }

    /// A turn in flight for a tab the user has since closed is dropped, not an
    /// error and not a panic.
    #[test]
    fn an_event_for_a_closed_tab_is_dropped() {
        let (mut app, _receivers) = app_with_tabs(1);
        let before = app.session.session_id;
        app.update(AppMessage::for_tab(
            TabId::new(99),
            AppMessage::SessionCreated {
                id: uuid::Uuid::now_v7(),
                title: "gone".into(),
                scene: None,
            },
        ));
        assert_eq!(app.session.session_id, before);
        assert!(app.staged_tab.is_none());
    }

    /// Which events carry a tab and which are the user's own setup. Session
    /// traffic is tagged; the catalog, the saved config, and an OAuth login are
    /// the same in every tab and stay app-wide.
    #[test]
    fn core_events_are_tagged_by_tab_unless_they_are_the_users_setup() {
        let (app, _receivers) = app_with_tabs(2);
        let second = app.tabs[1].id;

        let scoped = app.map_event(Event::Core {
            tab: second,
            event: CoreEvent::TokenReceived {
                content: "hi".into(),
            },
        });
        match scoped {
            Some(AppMessage::Tab { tab, msg }) => {
                assert_eq!(tab, second);
                assert!(matches!(*msg, AppMessage::Session(_)));
            }
            _ => panic!("a stream event belongs to its tab"),
        }

        let global = app.map_event(Event::Core {
            tab: second,
            event: CoreEvent::ConfigSaved,
        });
        assert!(
            matches!(global, Some(AppMessage::ConfigSaved)),
            "the saved config is not one tab's"
        );
    }

    /// A new session in a background tab starts under *that* tab's default scene,
    /// which is the one its own config chain declares.
    #[test]
    fn a_background_tabs_scene_default_is_its_own() {
        let (mut app, _receivers) = app_with_tabs(2);
        let second = app.tabs[1].id;
        let scene = |name: &str| shuvarie_core::scenes::SceneListEntry {
            id: Some(name.into()),
            name: name.into(),
            description: None,
            switchable: true,
        };
        app.update(AppMessage::for_tab(
            second,
            AppMessage::ScenesLoaded {
                scenes: vec![scene("Beta")],
                default: Some("Beta".into()),
                warnings: Vec::new(),
            },
        ));
        assert_eq!(app.scene_entries.len(), 0, "the active tab kept its own");
        assert_eq!(app.tabs[1].scenes.len(), 1);

        let msg = app.map_event(Event::Core {
            tab: second,
            event: CoreEvent::SessionStarted,
        });
        assert!(
            matches!(msg, Some(AppMessage::Tab { msg, .. })
                if matches!(*msg, AppMessage::SceneChanged { ref name } if name.as_deref() == Some("Beta"))),
            "the reporting tab's default, not the one on screen"
        );
    }

    /// `ScenesLoaded` for the tab on screen does reach the switcher, so a
    /// single-tab run and a switch back behave as they always did.
    #[test]
    fn the_active_tabs_scene_set_fills_the_switcher() {
        let (mut app, _receivers) = app_with_tabs(2);
        let first = app.tabs[0].id;
        app.update(AppMessage::for_tab(
            first,
            AppMessage::ScenesLoaded {
                scenes: vec![shuvarie_core::scenes::SceneListEntry {
                    id: Some("Plan".into()),
                    name: "Plan".into(),
                    description: None,
                    switchable: true,
                }],
                default: None,
                warnings: Vec::new(),
            },
        ));
        assert_eq!(app.scene_entries.len(), 1);
        app.switch_to_position(1);
        assert!(app.scene_entries.is_empty(), "the other tab has its own");
        app.switch_to_position(0);
        assert_eq!(app.scene_entries.len(), 1, "and gets it back on return");
    }

    /// The picker and the tree list one store, so a background tab's answer is
    /// dropped rather than drawn over another tab's session.
    #[test]
    fn interactive_answers_from_a_background_tab_are_ignored() {
        let (mut app, _receivers) = app_with_tabs(2);
        let second = app.tabs[1].id;

        app.update(AppMessage::for_tab(
            second,
            AppMessage::SessionsLoaded {
                sessions: vec![summary("theirs")],
            },
        ));
        assert!(app.session_picker.sessions.is_empty());
        assert!(!app.tree_popup.open);
    }

    /// The effect `/newtab` leaves for the render loop: the loop owns the
    /// spawner, so the App can only ask.
    fn new_tab_effect(args: Option<&str>) -> Option<AppEffect> {
        let (mut app, _receivers) = app_with_tabs(1);
        app.run_command(CommandAction::NewTab, args.map(str::to_string))
    }

    #[test]
    fn newtab_without_a_path_inherits_the_active_tabs_workspace() {
        let mut app = app_with(connected());
        app.welcome.close();
        app.overlay = Overlay::None;
        let effect = app.run_command(CommandAction::NewTab, None);
        assert!(
            matches!(effect, Some(AppEffect::SpawnTab { path: None })),
            "no path means the tab I am looking at, not the process"
        );
        // The loop resolves it with `active_root`, which is the strip's tab.
        assert_eq!(app.active_root(), app.tabs[0].root);
    }

    #[test]
    fn newtab_with_a_path_carries_it() {
        let effect = new_tab_effect(Some("/somewhere/else"));
        assert!(
            matches!(&effect, Some(AppEffect::SpawnTab { path: Some(path) })
                if path == &PathBuf::from("/somewhere/else")),
            "got {effect:?}"
        );
    }

    #[test]
    fn newtab_expands_a_leading_tilde() {
        let Some(home) = dirs::home_dir() else {
            return; // no home to expand against
        };
        let app = app_with(connected());
        assert_eq!(app.tab_path("~"), home);
        assert_eq!(app.tab_path("~/projects/x"), home.join("projects/x"));
        // Only a *leading* tilde expands; the rest is an ordinary path.
        assert_eq!(app.tab_path("/a/~/b"), PathBuf::from("/a/~/b"));
    }

    #[test]
    fn closing_the_last_tab_is_refused() {
        let (mut app, _receivers) = app_with_tabs(1);
        let effect = app.run_command(CommandAction::CloseTab, None);
        assert!(
            effect.is_none(),
            "there is no core to stop and nothing to draw afterwards"
        );
        assert_eq!(app.tabs.len(), 1, "the strip is untouched");
        assert!(
            app.session
                .error
                .as_deref()
                .is_some_and(|e| e.contains("/quit")),
            "the error says what to do instead: {:?}",
            app.session.error
        );
    }

    #[test]
    fn closing_a_tab_asks_the_loop_to_stop_the_tab_on_screen() {
        let (mut app, _receivers) = app_with_tabs(2);
        app.update(AppMessage::GotoTab { position: 1 });
        let closing = app.tabs[1].id;

        let effect = app.run_command(CommandAction::CloseTab, None);
        assert!(
            matches!(effect, Some(AppEffect::CloseTab { id }) if id == closing),
            "the loop is told which core to stop"
        );
        // The strip is untouched until the loop answers with `TabClosed`: the
        // App cannot hand the screen over while its own sender for the closing
        // tab is still live, and that is the loop's report to make.
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(
            app.active_index(),
            1,
            "the tab stays on screen until its core is stopped"
        );
    }

    #[test]
    fn a_tab_opened_by_the_loop_is_shown_and_offered_to_it() {
        let (mut app, _receivers) = app_with_tabs(1);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        app.update(AppMessage::TabOpened {
            root: PathBuf::from("/elsewhere/project"),
            cmd_tx: tx,
        });

        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active_index(), 1, "a new tab is the one you see");
        let id = app.take_opened_tab().expect("the loop registers the core");
        assert_eq!(id, app.tabs[1].id);
        assert!(app.take_opened_tab().is_none(), "the outbox drains once");
        // The invariants that make the staging work.
        assert!(app.tabs[1].screen.is_none(), "the new tab is staged");
        assert!(app.tabs[0].screen.is_some(), "the old one is parked");
        assert_eq!(
            app.tabs[1].root,
            PathBuf::from("/elsewhere/project"),
            "the tab carries the workspace its core was spawned for"
        );
    }

    #[test]
    fn a_tab_that_will_not_open_explains_itself_and_adds_nothing() {
        let (mut app, _receivers) = app_with_tabs(1);
        app.update(AppMessage::TabOpenFailed {
            root: PathBuf::from("/nope"),
            error: "/nope: No such file or directory".into(),
        });
        assert_eq!(app.tabs.len(), 1);
        let error = app.session.error.as_deref().expect("the user is told why");
        assert!(error.contains("/nope"), "{error}");
        assert!(app.take_opened_tab().is_none());
    }

    #[test]
    fn closing_the_active_tab_hands_the_screen_to_a_neighbour() {
        let (mut app, _receivers) = app_with_tabs(3);
        app.update(AppMessage::GotoTab { position: 0 });
        let closing = app.tabs[0].id;
        app.session
            .input
            .buffer
            .set("draft that goes away with the tab");

        app.update(AppMessage::TabClosed { id: closing });

        assert_eq!(app.tabs.len(), 2);
        assert!(!app.tabs.iter().any(|tab| tab.id == closing));
        assert_eq!(app.active_index(), 0, "the next tab took the position");
        assert!(app.tabs[0].screen.is_none(), "and is the one staged");
        assert!(app.tabs[1].screen.is_some());
        assert!(
            app.session.input.is_empty(),
            "the closed tab's draft did not follow it"
        );
        // The closed tab's sender went with it: the remaining tab's core is the
        // one the app now addresses.
        assert!(app.ctx.cmd_tx.same_channel(&app.tabs[0].cmd_tx));
    }

    #[test]
    fn closing_a_background_tab_leaves_the_screen_alone() {
        let (mut app, _receivers) = app_with_tabs(3);
        app.update(AppMessage::GotoTab { position: 1 });
        app.session.input.buffer.set("still typing here");
        let staged = app.tabs[1].id;
        let closing = app.tabs[2].id;

        app.update(AppMessage::TabClosed { id: closing });

        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.tabs[1].id, staged, "the visible tab did not move");
        assert!(app.tabs[1].screen.is_none(), "the same tab is still staged");
        assert_eq!(app.session.input.buffer.value, "still typing here");
    }

    #[test]
    fn the_tab_commands_parse_and_closetab_takes_no_arguments() {
        use super::super::commands::{CommandRef, parse_command};

        let parsed = parse_command("/newtab /tmp/x").expect("newtab takes a path");
        assert_eq!(parsed.action, CommandAction::NewTab);
        assert_eq!(parsed.args.as_deref(), Some("/tmp/x"));
        assert_eq!(
            parse_command("/newtab").map(|p| p.action),
            Some(CommandAction::NewTab)
        );

        assert_eq!(
            parse_command("/closetab").map(|p| p.action),
            Some(CommandAction::CloseTab)
        );
        assert!(
            parse_command("/closetab extra").is_none(),
            "closing the tab you name is not a thing; the active one closes"
        );

        // The aliases the menus show.
        assert_eq!(
            CommandRef::Builtin(CommandAction::NewTab).slash_alias(),
            "newtab"
        );
        assert_eq!(
            CommandRef::Builtin(CommandAction::CloseTab).slash_alias(),
            "closetab"
        );
    }

    #[test]
    fn alt_arrows_cycle_and_ctrl_digits_jump() {
        let (app, _receivers) = app_with_tabs(3);
        let alt = |code| {
            Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
                code,
                Modifiers::ALT,
            )))
        };
        let ctrl = |code| {
            Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
                code,
                Modifiers::CONTROL,
            )))
        };

        assert!(matches!(
            app.map_event(alt(KeyCode::Right)),
            Some(AppMessage::CycleTab { forward: true })
        ));
        assert!(matches!(
            app.map_event(alt(KeyCode::Left)),
            Some(AppMessage::CycleTab { forward: false })
        ));
        assert!(matches!(
            app.map_event(ctrl(KeyCode::Char('3'))),
            Some(AppMessage::GotoTab { position: 2 })
        ));
        // A digit with no tab behind it still maps; the update is what ignores
        // it, so the key never falls through to the composer and gets typed.
        assert!(matches!(
            app.map_event(ctrl(KeyCode::Char('9'))),
            Some(AppMessage::GotoTab { position: 8 })
        ));
        // `Alt+<digit>` no longer jumps: that chord belongs to the composer.
        assert!(
            !matches!(
                app.map_event(alt(KeyCode::Char('3'))),
                Some(AppMessage::GotoTab { .. })
            ),
            "Alt+digit is not a tab key"
        );
        // The plain digit is text.
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(
                termina::event::KeyEvent::new(KeyCode::Char('2'), Modifiers::NONE)
            ))),
            Some(AppMessage::Session(SessionMessage::Text(_)))
        ));
    }

    #[test]
    fn configured_keys_rebind_app_actions() {
        let (mut app, _receivers) = app_with_rx(connected());
        active_session(&mut app);
        let mut keys = KeysConfig::default();
        keys.set(
            KeyAction::CommandMenu,
            vec![shuvarie_core::KeyChord::parse("Ctrl+K").unwrap()],
        );
        keys.set(
            KeyAction::Quit,
            vec![shuvarie_core::KeyChord::parse("Ctrl+Q").unwrap()],
        );
        app.apply_keys(&keys);

        let ctrl = |c| {
            Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
                KeyCode::Char(c),
                Modifiers::CONTROL,
            )))
        };
        assert!(matches!(
            app.map_event(ctrl('k')),
            Some(AppMessage::OpenCommandMenu)
        ));
        assert!(!matches!(
            app.map_event(ctrl('m')),
            Some(AppMessage::OpenCommandMenu)
        ));
        assert!(matches!(
            app.map_event(ctrl('q')),
            Some(AppMessage::RequestQuit)
        ));
        // With the quit action moved, Ctrl+C no longer quits on an empty
        // composer, but it still clears a draft through `clear-input`.
        assert!(!matches!(
            app.map_event(ctrl('c')),
            Some(AppMessage::RequestQuit)
        ));
        app.session.input.buffer.set("draft");
        assert!(matches!(
            app.map_event(ctrl('c')),
            Some(AppMessage::Session(SessionMessage::Text(
                TextAreaMessage::Clear
            )))
        ));
    }

    #[test]
    fn configured_keys_rebind_tab_chords() {
        let (mut app, _receivers) = app_with_tabs(3);
        let mut keys = KeysConfig::default();
        keys.set(
            KeyAction::TabNext,
            vec![shuvarie_core::KeyChord::parse("Alt+L").unwrap()],
        );
        keys.set(
            KeyAction::Tab2,
            vec![shuvarie_core::KeyChord::parse("F2").unwrap()],
        );
        app.apply_keys(&keys);

        let alt = |code| {
            Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
                code,
                Modifiers::ALT,
            )))
        };
        assert!(matches!(
            app.map_event(alt(KeyCode::Char('l'))),
            Some(AppMessage::CycleTab { forward: true })
        ));
        assert!(!matches!(
            app.map_event(alt(KeyCode::Right)),
            Some(AppMessage::CycleTab { .. })
        ));
        assert!(matches!(
            app.map_event(Event::Terminal(TermEvent::Key(
                termina::event::KeyEvent::new(KeyCode::Function(2), Modifiers::NONE)
            ))),
            Some(AppMessage::GotoTab { position: 1 })
        ));
    }

    /// One row of a configured scene set; `None` is the built-in Default.
    fn scene_entry(id: Option<&str>, switchable: bool) -> shuvarie_core::scenes::SceneListEntry {
        let name = id.unwrap_or(shuvarie_core::scenes::DEFAULT_SCENE_NAME);
        shuvarie_core::scenes::SceneListEntry {
            id: id.map(str::to_string),
            name: name.to_string(),
            description: None,
            switchable,
        }
    }

    fn ctrl_alt_key(code: KeyCode) -> Event {
        Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
            code,
            Modifiers::CONTROL | Modifiers::ALT,
        )))
    }

    /// `Ctrl+Alt+←/→` walks the configured set, wrapping at either end, and
    /// asks the core to switch (the core, not the app, is the authority).
    #[test]
    fn ctrl_alt_arrows_cycle_scenes_and_wrap() {
        let (mut app, mut rx) = app_with_rx(connected());
        app.welcome.close();
        app.overlay = Overlay::None;
        app.update(AppMessage::ScenesLoaded {
            scenes: vec![
                scene_entry(None, true),
                scene_entry(Some("Plan"), true),
                scene_entry(Some("Review"), true),
            ],
            default: None,
            warnings: Vec::new(),
        });
        assert_eq!(app.current_scene, None, "the built-in scene is current");

        // Route a chord the way the render loop does, then report the scene it
        // asked for (`None` = the built-in Default).
        let mut cycle = |app: &mut App, code| {
            let msg = app.map_event(ctrl_alt_key(code)).expect("the chord maps");
            app.update(msg);
            match rx.try_recv().expect("a switch is sent") {
                shuvarie_core::Command::SwitchScene { name } => name,
                other => panic!("unexpected command: {other:?}"),
            }
        };

        assert_eq!(cycle(&mut app, KeyCode::Right).as_deref(), Some("Plan"));
        // Backward from the built-in scene wraps to the last one.
        assert_eq!(cycle(&mut app, KeyCode::Left).as_deref(), Some("Review"));

        // Forward from the last one wraps to the built-in Default, which the
        // core names with `None`.
        app.set_scene(Some("Review".into()));
        assert_eq!(cycle(&mut app, KeyCode::Right), None);
        app.set_scene(Some("Plan".into()));
        assert_eq!(cycle(&mut app, KeyCode::Left), None);

        // A set with one scene has nowhere to go, and the key is not typed.
        app.update(AppMessage::ScenesLoaded {
            scenes: vec![scene_entry(Some("Plan"), true)],
            default: None,
            warnings: Vec::new(),
        });
        assert!(matches!(
            app.map_event(ctrl_alt_key(KeyCode::Right)),
            Some(AppMessage::CycleScene { forward: true })
        ));
        let msg = app
            .map_event(ctrl_alt_key(KeyCode::Right))
            .expect("the chord maps");
        app.update(msg);
        assert!(rx.try_recv().is_err(), "no scene is asked for");
    }

    /// The cycle steps over a scene that cannot be entered anymore: an
    /// interlude-less scene in a session that already has messages.
    #[test]
    fn a_mid_session_cycle_skips_start_only_scenes() {
        let (mut app, mut rx) = app_with_rx(connected());
        app.welcome.close();
        app.overlay = Overlay::None;
        app.update(AppMessage::ScenesLoaded {
            scenes: vec![
                scene_entry(None, true),
                scene_entry(Some("Draft"), false),
                scene_entry(Some("Review"), true),
            ],
            default: None,
            warnings: Vec::new(),
        });
        assert!(
            !app.session.has_messages(),
            "a fresh session may enter any scene"
        );
        app.session.update(SessionMessage::TurnStarted {
            content: "hello".into(),
            attachments: Vec::new(),
            steered: false,
        });

        let msg = app
            .map_event(ctrl_alt_key(KeyCode::Right))
            .expect("the chord maps");
        app.update(msg);
        match rx.try_recv().expect("a switch is sent") {
            shuvarie_core::Command::SwitchScene { name } => {
                assert_eq!(name.as_deref(), Some("Review"), "Draft is stepped over");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn btw_command_sends_the_side_question_and_bare_btw_explains_usage() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        let main_tab = app.tabs[0].id;

        app.run_command(CommandAction::Btw, Some("  why is this failing?  ".into()));
        let commands = take_commands(&mut rx);
        let sent: Vec<(u64, String)> = commands
            .iter()
            .filter_map(|cmd| match cmd {
                shuvarie_core::Command::SideQuestion { id, question } => {
                    Some((*id, question.clone()))
                }
                _ => None,
            })
            .collect();
        assert!(
            sent == vec![(0, "why is this failing?".to_string())],
            "{commands:?}"
        );
        assert_eq!(app.tabs.len(), 2, "the side question opens in a new tab");
        let side_tab = app.tabs[1].id;
        assert_eq!(app.active, side_tab, "and the new tab is focused");
        assert_eq!(
            app.tabs[1].kind,
            TabKind::SideQuestion {
                id: 0,
                parent: main_tab,
                label: "btw: why is this failing?".into(),
            }
        );
        assert!(app.session.is_side_question_tab());
        assert!(
            app.tabs[1].cmd_tx.same_channel(&app.tabs[0].cmd_tx),
            "the side tab shares its parent's core"
        );

        app.run_command(CommandAction::Btw, None);
        assert!(take_commands(&mut rx).is_empty(), "no question, no command");
        assert_eq!(app.session.error.as_deref(), Some("usage: /btw <question>"));
    }

    #[test]
    fn side_question_events_and_asks_are_routed_by_fork_id_to_their_own_tab() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        let main_tab = app.tabs[0].id;
        app.run_command(CommandAction::Btw, Some("side?".into()));
        let side_tab = app.tabs[1].id;
        app.update(AppMessage::GotoTab { position: 0 });
        assert_eq!(app.active, main_tab, "back on the main session");
        let _ = take_commands(&mut rx);

        // The side update arrives on the parent core's stream and lands in the
        // fork's parked tab, not the main session the user is looking at.
        let msg = app
            .map_event(Event::Core {
                tab: main_tab,
                event: CoreEvent::SideQuestion {
                    id: 0,
                    event: shuvarie_core::SideQuestionEvent::Token {
                        content: "side answer".into(),
                    },
                },
            })
            .expect("the side event maps");
        assert!(matches!(
            &msg,
            AppMessage::Tab { tab, msg }
                if *tab == side_tab
                    && matches!(**msg, AppMessage::Session(SessionMessage::SideQuestion(_)))
        ));
        app.update(msg);
        assert!(
            app.tabs[1]
                .screen
                .as_ref()
                .is_some_and(SessionScreen::side_question_open),
            "a background tab keeps its own side-question panel"
        );
        assert!(
            !app.session.side_question_open(),
            "the active tab is untouched"
        );

        // A side permission ask carries the fork id and routes the same way;
        // the main turn's own ask (side: None) stays on the main tab.
        let msg = app
            .map_event(Event::Core {
                tab: main_tab,
                event: CoreEvent::PermissionRequested {
                    id: 3,
                    side: Some(0),
                    description: "Read `secret.txt`".into(),
                    allow_session: true,
                    allow_dir: false,
                },
            })
            .expect("the side ask maps");
        assert!(matches!(&msg, AppMessage::Tab { tab, .. } if *tab == side_tab));
        app.update(msg);
        assert!(app.tabs[1].screen.as_ref().unwrap().permission.open);
        assert!(!app.session.permission.open, "the main screen stays clear");

        let msg = app
            .map_event(Event::Core {
                tab: main_tab,
                event: CoreEvent::PermissionRequested {
                    id: 4,
                    side: None,
                    description: "Run `cargo test`".into(),
                    allow_session: true,
                    allow_dir: false,
                },
            })
            .expect("the main ask maps");
        assert!(matches!(&msg, AppMessage::Tab { tab, .. } if *tab == main_tab));

        // An update for a fork that has no tab is dropped instead of landing
        // in the main session.
        assert!(
            app.map_event(Event::Core {
                tab: main_tab,
                event: CoreEvent::SideQuestion {
                    id: 99,
                    event: shuvarie_core::SideQuestionEvent::Done,
                },
            })
            .is_none()
        );
    }

    #[test]
    fn escape_on_a_running_side_question_tab_closes_it_and_cancels_the_fork() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        let main_tab = app.tabs[0].id;
        app.run_command(CommandAction::Btw, Some("side?".into()));
        assert_eq!(app.tabs.len(), 2);
        let _ = take_commands(&mut rx);

        let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(key)))
            .expect("Escape maps");
        app.update(msg);
        assert_eq!(app.tabs.len(), 1, "the side tab closes");
        assert_eq!(app.active, main_tab, "and the main session is shown again");
        assert!(!app.session.is_side_question_tab());
        let commands = take_commands(&mut rx);
        assert!(
            commands
                .iter()
                .any(|cmd| matches!(cmd, shuvarie_core::Command::CancelSideQuestion { id: 0 })),
            "{commands:?}"
        );
        assert!(
            app.map_event(Event::Core {
                tab: main_tab,
                event: CoreEvent::SideQuestion {
                    id: 0,
                    event: shuvarie_core::SideQuestionEvent::Done,
                },
            })
            .is_none(),
            "late events from the closed fork are dropped"
        );
    }

    /// Each `/btw` gets its own tab with its own fork id, so several side
    /// questions can run at once and each update lands on the right one.
    #[test]
    fn several_side_question_tabs_coexist_and_navigate() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        let main_tab = app.tabs[0].id;

        app.run_command(CommandAction::Btw, Some("first?".into()));
        let side1 = app.tabs[1].id;
        app.update(AppMessage::GotoTab { position: 0 });
        app.run_command(CommandAction::Btw, Some("second?".into()));
        let side2 = app.tabs[2].id;
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(app.tabs[1].side_question_id(), Some(0));
        assert_eq!(app.tabs[2].side_question_id(), Some(1));
        assert_eq!(app.active, side2);
        let sent: Vec<(u64, String)> = take_commands(&mut rx)
            .into_iter()
            .filter_map(|cmd| match cmd {
                shuvarie_core::Command::SideQuestion { id, question } => Some((id, question)),
                _ => None,
            })
            .collect();
        assert_eq!(
            sent,
            vec![(0, "first?".to_string()), (1, "second?".to_string())]
        );
        assert!(app.tabs.iter().all(|tab| tab.root == app.tabs[0].root));
        assert!(
            app.tabs[2].cmd_tx.same_channel(&app.tabs[0].cmd_tx),
            "both forks share the main tab's core"
        );

        // While side2 is on screen, an update for side1 routes to side1's
        // parked screen and leaves side2's fork running.
        let msg = app
            .map_event(Event::Core {
                tab: main_tab,
                event: CoreEvent::SideQuestion {
                    id: 0,
                    event: shuvarie_core::SideQuestionEvent::Token {
                        content: "one".into(),
                    },
                },
            })
            .expect("maps");
        assert!(matches!(&msg, AppMessage::Tab { tab, .. } if *tab == side1));
        app.update(msg);
        assert!(app.tabs[1].screen.as_ref().unwrap().side_question_running());
        assert!(app.session.side_question_running());

        // Closing side1 leaves side2 and the main tab alone.
        app.update(AppMessage::GotoTab { position: 1 });
        let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(key)))
            .expect("Escape maps");
        app.update(msg);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.tabs[0].id, main_tab);
        assert_eq!(app.tabs[1].id, side2);
        assert_eq!(app.active, side2, "the neighbour takes the screen");
    }

    /// A side-question tab is read-only: the app-level command menu, search,
    /// and scene chords are not reachable from it (they share the parent core).
    #[test]
    fn side_question_tab_keeps_the_main_session_chords_out() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        let main_tab = app.tabs[0].id;
        app.run_command(CommandAction::Btw, Some("side?".into()));
        let side_tab = app.active;
        let _ = take_commands(&mut rx);

        let ctrl_m = termina::event::KeyEvent::new(KeyCode::Char('m'), Modifiers::CONTROL);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(ctrl_m)))
            .expect("the key maps to the side panel");
        assert!(matches!(msg, AppMessage::Session(SessionMessage::Side(_))));
        app.update(msg);
        assert!(!app.command_menu.open, "no command menu on a side tab");
        assert!(matches!(app.overlay, Overlay::None));
        assert!(
            app.map_event(Event::Core {
                tab: main_tab,
                event: CoreEvent::SessionStarted,
            })
            .is_some()
        );

        // Alt+Left still navigates back to the main session tab.
        let alt_left = termina::event::KeyEvent::new(KeyCode::Left, Modifiers::ALT);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(alt_left)))
            .expect("Alt+Left maps while on a side tab");
        assert!(matches!(msg, AppMessage::CycleTab { forward: false }));
        app.update(msg);
        assert_eq!(app.active, main_tab);
        assert_ne!(app.active, side_tab);

        // And `Ctrl+<digit>` jumps by position from a side tab too.
        let ctrl_2 = termina::event::KeyEvent::new(KeyCode::Char('2'), Modifiers::CONTROL);
        let msg = app
            .map_event(Event::Terminal(TermEvent::Key(ctrl_2)))
            .expect("Ctrl+2 maps while on a side tab");
        assert!(matches!(msg, AppMessage::GotoTab { position: 1 }));
        app.update(msg);
        assert_eq!(app.active, side_tab);
    }

    /// Closing the main session tab while its side questions are open takes
    /// them with it (they share its core), and refuses when nothing would
    /// remain.
    #[test]
    fn closing_the_main_tab_closes_its_side_question_tabs() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.run_command(CommandAction::Btw, Some("side?".into()));
        let main_tab = app.tabs[0].id;
        app.update(AppMessage::GotoTab { position: 0 });
        assert_eq!(app.active, main_tab);
        let _ = take_commands(&mut rx);

        // Only the main tab and its side tab exist: closing would leave none.
        assert!(app.run_command(CommandAction::CloseTab, None).is_none());
        assert_eq!(app.tabs.len(), 2);
        assert!(
            app.session
                .error
                .as_deref()
                .is_some_and(|error| error.contains("last tab"))
        );

        // With another session tab around, closing the main one closes its side
        // tabs too and cancels their forks.
        let (mut app, mut receivers) = app_with_tabs(2);
        let first = app.tabs[0].id;
        let second = app.tabs[1].id;
        app.run_command(CommandAction::Btw, Some("side?".into()));
        assert_eq!(app.tabs.len(), 3);
        let side_tab = app.tabs[2].id;
        app.update(AppMessage::GotoTab { position: 0 });
        let _ = take_commands(&mut receivers[0]);
        let effect = app.run_command(CommandAction::CloseTab, None);
        assert!(matches!(effect, Some(AppEffect::CloseTab { id }) if id == first));
        let _ = take_commands(&mut receivers[0]);
        // The loop answers `TabClosed` after stopping the core; applying it here
        // removes the main tab and its side tab together, cancelling the fork
        // through the shared core on the way out.
        app.update(AppMessage::TabClosed { id: first });
        let commands = take_commands(&mut receivers[0]);
        assert!(
            commands
                .iter()
                .any(|cmd| matches!(cmd, shuvarie_core::Command::CancelSideQuestion { id: 0 })),
            "{commands:?}"
        );
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.tabs[0].id, second);
        assert_eq!(app.active, second);
        assert!(app.tabs.iter().all(|tab| tab.id != side_tab));
    }

    #[test]
    fn side_question_label_previews_one_line() {
        assert_eq!(
            side_question_label("  why is\nthis   failing?  "),
            "btw: why is this failing?"
        );
        let long = "a".repeat(40);
        let label = side_question_label(&long);
        assert!(label.starts_with("btw: aaaa"), "{label}");
        assert!(label.ends_with('…'), "{label}");
    }

    /// A background `/btw` tab that closes itself (its Escape routed through
    /// `apply_to_tab`) must not leave the working slots holding a removed tab's
    /// state: the active tab's screen, sender, and session come back intact.
    #[test]
    fn a_background_side_question_tab_closing_restores_the_active_tab() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.session.session_title = Some("main".into());
        let main_tab = app.tabs[0].id;
        app.run_command(CommandAction::Btw, Some("side?".into()));
        let side_tab = app.tabs[1].id;
        app.update(AppMessage::GotoTab { position: 0 });
        let _ = take_commands(&mut rx);
        assert_eq!(app.active, main_tab);

        let effect = app.update(AppMessage::Tab {
            tab: side_tab,
            msg: Box::new(AppMessage::Session(SessionMessage::Side(
                crate::tui::session::side_question::SideQuestionMessage::Dismiss,
            ))),
        });
        assert!(
            effect.is_none(),
            "closing a side tab is carried out in the app loop"
        );
        assert_eq!(app.tabs.len(), 1, "the side tab is gone");
        assert_eq!(app.active, main_tab);
        assert_eq!(
            app.session.session_title.as_deref(),
            Some("main"),
            "the working slots still hold the active tab"
        );
        assert!(
            app.ctx.cmd_tx.same_channel(&app.tabs[0].cmd_tx),
            "and its core sender"
        );
        assert!(
            app.session_picker.active_id.is_none(),
            "nothing of the removed tab's staging lingers"
        );
    }

    /// A connection-scoped command reaches each core once even with `/btw`
    /// tabs sharing a parent's core.
    #[test]
    fn global_commands_dedupe_shared_side_question_cores() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.run_command(CommandAction::Btw, Some("side?".into()));
        app.update(AppMessage::GotoTab { position: 0 });
        let _ = take_commands(&mut rx);
        app.run_command(CommandAction::Reload, None);
        let reloads = take_commands(&mut rx)
            .into_iter()
            .filter(|cmd| matches!(cmd, shuvarie_core::Command::Reload))
            .count();
        assert_eq!(reloads, 1, "the shared core gets one Reload, not two");
    }

    #[test]
    fn settings_command_opens_the_overlay_and_asks_the_core_for_a_snapshot() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.run_command(CommandAction::OpenSettings, None);
        assert!(matches!(app.overlay, Overlay::Settings));
        assert!(app.settings_editor.open);
        assert!(
            take_commands(&mut rx)
                .iter()
                .any(|cmd| matches!(cmd, shuvarie_core::Command::LoadSettings)),
            "opening settings asks the active core for the layers"
        );
    }

    #[test]
    fn settings_loaded_applies_the_ui_prefs_live() {
        let (mut app, mut rx) = app_with_rx(connected());
        active_session(&mut app);
        app.run_command(CommandAction::OpenSettings, None);
        let _ = take_commands(&mut rx);

        let mut effective = shuvarie_core::Config::default();
        effective.ui.sidebar = shuvarie_core::SidebarPref::Collapsed;
        effective.ui.copy_on_select = true;
        let snapshot = shuvarie_core::SettingsSnapshot {
            global: shuvarie_core::Config::default(),
            local: shuvarie_core::Config::default(),
            effective,
            global_path: PathBuf::from("/tmp/global.kdl"),
            local_path: PathBuf::from("/tmp/local.kdl"),
            local_writable: true,
            local_readonly_reason: None,
            explicit_config: false,
        };
        app.update(AppMessage::SettingsLoaded {
            snapshot: Box::new(snapshot),
        });
        assert_eq!(app.ui.sidebar, shuvarie_core::SidebarPref::Collapsed);
        assert!(app.ui.copy_on_select);
        assert!(
            take_commands(&mut rx).is_empty(),
            "a snapshot from opening settings does not broadcast a reload"
        );
    }
}
