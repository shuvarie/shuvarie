use std::io::{self, Write};
use std::time::{Duration, Instant};

use std::collections::HashMap;

use futures_util::StreamExt;
use futures_util::stream::{BoxStream, SelectAll};
use ratatui::prelude::*;
use termina::{
    EventReader, EventStream, PlatformTerminal, Terminal,
    escape::csi::{Csi, Keyboard, Window},
    event::Event as TerminalEvent,
};

use shuvarie_core::{Config, Connections, ThemeSet};

use crate::tui::event::Event;

use self::app::{App, AppEffect, AppMessage};
use self::tabs::TabId;
use crate::spawn::CoreHandle;
use crate::spawn::CoreSpawner;
use shuvarie_core::StartupSession;
use tokio::sync::mpsc::Receiver;

pub mod add_decision_provider;
pub mod add_provider;
mod app;
mod assisted_by;
/// The `/attach` picker: a centred fuzzy finder over a directory, whose pick
/// lands in the composer's pending attachment strip.
mod attach;
mod auth;
/// The `/codemode` overlay: whether the scripting tool is offered, how it
/// presents the roster, and the limits a script runs under.
mod codemode;
mod command_menu;
mod commands;
mod components;
mod confirm_quit;
mod context;
mod escape;
mod event;
/// The worktree reads and writes behind the unstaged-files guard (`git
/// status`, `git add`).
mod git_status;
/// Filesystem watch on the workspace's git `HEAD` file: the sidebar branch
/// label refreshes on checkouts made outside the TUI.
mod git_watch;
pub mod goal_popup;
/// The slash-command guardrail prompt: a trigger-prefixed submit that matched
/// no command is held for confirmation instead of being sent as prose.
mod guard;
mod history_search;
/// Opt-in raw input tracing (`SHUVARIE_TRACE_INPUT`), for diagnosing file
/// drops.
mod input_trace;
mod list;
/// The `/manage-attachments` dialog: the composer's pending attachments as one
/// list to add to, reorder, and remove from.
mod manage_attachments;
mod model_picker;
mod notify;
mod passphrase;
/// Classify a paste payload as ordinary text or a dropped file path.
mod paste_path;
/// The `/peak-table` popup: the active model's peak/off-peak windows, in the
/// schedule's timezone, UTC, or the user's local time.
mod peak_table;
mod permission;
mod popup;
/// The `/scan-providers` confirmation dialog: the providers whose key
/// variables the environment holds, offered as one batch to register.
mod provider_scan;
mod question;
mod registry;
mod scene;
mod screensaver;
mod search;
mod session;
mod session_picker;
/// The `/settings` overlay: staged edits for the global and local config
/// layers, saved with Ctrl+S.
mod settings;
mod sidebar;
mod slash;
mod spinner;
/// The "sync from…" picker: which copy of a registry a Ctrl+O sync reads.
mod sync_from;
/// The tab strip: one agent per tab, each with its own core task and workspace.
mod tabs;
mod terminal;
use self::terminal::*;
mod theme;
mod theme_picker;
mod title;
mod todo;
pub mod trust;
/// The unstaged-files guard prompt: a new turn submitted from a dirty worktree
/// is held for stage/send-anyway/abort.
mod unstaged;
mod utils;
mod variant;
mod viewer;
mod warning;
mod welcome;
mod workspace;

pub enum TuiResponse {
    SessionSaved { session_id: uuid::Uuid },
}

/// Every core the TUI drives: one per tab, plus the spawner that makes more.
///
/// The cores are held apart from the [`App`] because they are not model state:
/// each one is a running task with a command channel and an event stream, and
/// the loop multiplexes those streams. The App holds a sender per tab (to address
/// one agent) and the ids that name them.
struct Cores {
    spawner: CoreSpawner,
    /// Events from every tab's core, each tagged with the tab it came from.
    /// `SelectAll` retires a stream by itself once its core stops, so a closed
    /// tab leaves nothing behind here.
    events: SelectAll<BoxStream<'static, (TabId, shuvarie_core::Event)>>,
    /// Workspace watch wakeups, tagged the same way: a tab's sidebar refreshes
    /// its own branch label when its `.git/HEAD` moves. Unlike the event
    /// streams, these have no natural end, so closing a tab retires its stream
    /// through that tab's stop signal (see [`Cores::close`]).
    branches: SelectAll<BoxStream<'static, TabId>>,
    /// What stops each tab's core: its command sender and its task. The event
    /// receiver went into `events`, and the branch watch into `branches`.
    live: HashMap<TabId, LiveCore>,
}

struct LiveCore {
    cmd_tx: tokio::sync::mpsc::Sender<shuvarie_core::Command>,
    join: tokio::task::JoinHandle<()>,
    /// Ends this tab's branch-watch stream. A dropped sender resolves the
    /// receiver with an error, which the stream reads as "stop" — so dropping
    /// this releases the filesystem watch behind it.
    stop_watch: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Cores {
    fn new(spawner: CoreSpawner, tab: TabId, core: CoreHandle) -> Self {
        let mut cores = Self {
            spawner,
            events: SelectAll::new(),
            branches: SelectAll::new(),
            live: HashMap::new(),
        };
        cores.add(tab, core);
        cores
    }

    /// Takes over a freshly spawned core for `tab`.
    fn add(&mut self, tab: TabId, core: CoreHandle) {
        let parts = core.into_parts();
        let (stop_watch, stopped) = tokio::sync::oneshot::channel();
        self.events.push(core_events(tab, parts.event_rx));
        self.branches.push(branch_wakes(
            tab,
            git_watch::BranchWatch::start(&parts.root),
            stopped,
        ));
        self.live.insert(
            tab,
            LiveCore {
                cmd_tx: parts.cmd_tx,
                join: parts.join,
                stop_watch: Some(stop_watch),
            },
        );
    }

    /// Stops one tab's core and waits for it, which is where its session lock is
    /// released and its LSP and MCP managers stop.
    ///
    /// The App has already dropped its own sender for the tab by the time this
    /// runs; the sender dropped here is the last one.
    async fn close(&mut self, tab: TabId) -> Result<(), String> {
        let Some(live) = self.live.remove(&tab) else {
            return Ok(());
        };
        let LiveCore {
            cmd_tx,
            join,
            stop_watch,
        } = live;
        // Cut a live turn first. Dropping the sender ends the core's select loop,
        // but a turn already streaming runs in its own task: without the cancel
        // it would keep the model talking (and billing) with nowhere to deliver.
        // Unlike a quit, the process carries on, so this one is worth the send.
        let _ = cmd_tx.try_send(shuvarie_core::Command::CancelStream);
        drop(cmd_tx);
        // End the tab's branch stream, which drops the `.git/HEAD` watch it
        // holds. `BranchWatch::next` parks instead of resolving its channel, so
        // this signal is the only end the stream has; `unfold` drops its state
        // (watch included) the moment the stream yields `None`.
        drop(stop_watch);
        join.await.map_err(|e| format!("core task failed: {e}"))
    }

    /// Stops every core, once the App (and so its senders) is gone.
    async fn shutdown_all(self) {
        let Self { live, .. } = self;
        let mut joins = Vec::with_capacity(live.len());
        for (_, core) in live {
            drop(core.cmd_tx);
            joins.push(core.join);
        }
        // One task failing must not keep the others from being waited on, so
        // every handle is awaited and only then are the failures dropped: by
        // this point the process is exiting and there is no one left to tell.
        futures_util::future::join_all(joins).await;
    }
}

/// One tab's core events as a stream, tagged with the tab.
///
/// The stream ends when the core does (its event sender drops with the task),
/// which is what lets `SelectAll` retire it without the loop tracking it.
fn core_events(
    tab: TabId,
    event_rx: Receiver<shuvarie_core::Event>,
) -> BoxStream<'static, (TabId, shuvarie_core::Event)> {
    futures_util::stream::unfold((tab, event_rx), |(tab, mut event_rx)| async move {
        let event = event_rx.recv().await?;
        Some(((tab, event), (tab, event_rx)))
    })
    .boxed()
}

/// One tab's workspace watch as a stream of "this tab's branch may have
/// changed" wakeups, ending when the tab is closed.
///
/// `BranchWatch::next` never resolves to a closed channel: it parks instead, so
/// the watch cannot signal its own end. The `stop` signal is that end — dropped
/// by [`Cores::close`], which makes this stream yield `None` so `SelectAll`
/// retires it and the watch is dropped with it. Without it every closed tab
/// would leave an inotify subscription on a directory nothing draws, for the
/// rest of the run.
fn branch_wakes(
    tab: TabId,
    watch: git_watch::BranchWatch,
    stop: tokio::sync::oneshot::Receiver<()>,
) -> BoxStream<'static, TabId> {
    futures_util::stream::unfold(
        (tab, watch, stop),
        |(tab, mut watch, mut stop)| async move {
            tokio::select! {
                // The tab closed (or the signal was dropped): end the stream.
                _ = &mut stop => None,
                // Cancelling this future is safe: `BranchWatch::next` only
                // awaits its receiver, so a wakeup is either delivered or still
                // queued.
                _ = watch.next() => Some((tab, (tab, watch, stop))),
            }
        },
    )
    .boxed()
}
pub async fn run_tui(
    config: Config,
    theme_set: ThemeSet,
    spawner: CoreSpawner,
    core: CoreHandle,
) -> io::Result<Option<TuiResponse>> {
    let mut term = PlatformTerminal::new()?;
    term.enter_raw_mode()?;

    let reader = term.event_reader();
    let detected = self::theme::detect_variant(&mut term, &reader);
    let theme = theme_set.resolve(config.ui.theme.as_deref(), detected);
    let event_stream = EventStream::new(reader.clone(), |_| true);

    let window = term.get_dimensions()?;
    let initial_cols = window.cols;
    let derived_cell_size = match (window.pixel_width, window.pixel_height) {
        (Some(pixel_width), Some(pixel_height)) => {
            let width = pixel_width / window.cols.max(1);
            let height = pixel_height / window.rows.max(1);
            (width > 0 && height > 0).then_some((width, height))
        }
        _ => None,
    };
    let frame_budget = frame_budget(config.ui.frame_rate);
    let mut ui = config.ui;
    if ui.image.cell_size.is_none()
        && let Some(cell_size) = derived_cell_size
    {
        ui.image.cell_size = Some(cell_size);
    }
    // Graphical protocols need honest cell metrics to place images: when
    // the window ioctl report had no pixel dimensions, ask the terminal
    // directly (`CSI 16 t`) — kitty, Ghostty, foot, iTerm2, WezTerm and
    // Konsole all answer, and they are exactly the terminals whose graphic
    // protocol the auto-detection below selects.
    // Auto (`protocol` unset) detects from the terminal environment and
    // writes the choice back into the prefs — the App maps the resolved
    // value into both the chat pane's and the viewer's render path, so the
    // detection governs rendering, not only the probe below.
    let effective_image_protocol = *ui
        .image
        .protocol
        .get_or_insert_with(shuvarie_core::ImageProtocol::detect);
    if ui.image.cell_size.is_none()
        && !matches!(
            effective_image_protocol,
            shuvarie_core::ImageProtocol::Halfblocks
        )
    {
        ui.image.cell_size = probe_cell_size(&mut term, &reader)?;
    }
    let mut rat = ratatui::Terminal::new(TerminaBackend::new(term))?;
    let connections = Connections::load().map_err(|e| io::Error::other(e.to_string()))?;
    // The sidebar shows the workspace of the core this tab drives, not the one
    // the process was launched from: a tab spawned elsewhere has its own.
    let workspace = workspace::WorkspaceInfo::detect_at(core.root());
    let project_root = core.project_root().to_path_buf();
    let worktree = core.worktree().map(str::to_string);
    let app = App::new(
        ui,
        config.keys.clone(),
        codemode::CodemodePrefs::from_config(&config.codemode),
        config.assisted_by.clone(),
        theme,
        theme_set,
        detected,
        config.registries.clone(),
        connections,
        core.cmd_tx.clone(),
        initial_cols,
        workspace,
        project_root,
        worktree,
    );
    // One tab so far. Every later tab is spawned by a `SpawnTab` effect and
    // registered by the loop (see `Cores::add`); the watch on this tab's
    // workspace `HEAD` goes in with it.
    let cores = Cores::new(spawner, app.first_tab(), core);

    init_terminal(rat.backend_mut().terminal_mut())?;

    // Decide how modified keys reach the TUI before the render loop starts
    // consuming events: the probe shares the reader, so any keystrokes typed
    // during the wait stay buffered and are delivered by the stream later.
    let modify_other_keys = probe_keyboard_protocol(rat.backend_mut().terminal_mut(), &reader)?;

    let (session_id, cores) = render_tui(app, &mut rat, cores, event_stream, frame_budget).await?;

    let deinit = deinit_terminal(rat.backend_mut().terminal_mut(), modify_other_keys);
    deinit?;
    // Every tab's scroll was persisted on the way out, and the App took its
    // command senders with it, so each core's select loop has already broken;
    // waiting on them releases the session locks and stops LSP and MCP before the
    // terminal is handed back.
    cores.shutdown_all().await;

    if let Some(session_id) = session_id {
        return Ok(Some(TuiResponse::SessionSaved { session_id }));
    }

    Ok(None)
}

/// Minimum interval between frames. `None` disables the cap (one draw per
/// event, the original behavior).
fn frame_budget(frame_rate: u32) -> Option<Duration> {
    if frame_rate == 0 {
        None
    } else {
        Some(Duration::from_secs_f64(1.0 / frame_rate as f64))
    }
}

/// Helper function for rendering TUI and handling errors.
///
/// All events flow through one scheduler: each wake applies the event (core
/// events are drained as a batch) and then either draws — when the frame
/// budget has elapsed — or arms a deadline at `last_draw + budget` so further
/// events coalesce into the pending frame. Terminal input outranks core
/// events, and input latency is bounded by one frame budget.
async fn render_tui(
    mut app: App,
    rat: &mut ratatui::Terminal<TerminaBackend<PlatformTerminal>>,
    mut cores: Cores,
    mut event_stream: EventStream,
    frame_budget: Option<Duration>,
) -> io::Result<(Option<uuid::Uuid>, Cores)>
where
    io::Error: From<<TerminaBackend<PlatformTerminal> as Backend>::Error>,
{
    let mut last_draw: Instant;
    // A pending frame deadline armed when an event arrived too soon after
    // the last draw. `None` means no frame is pending.
    let mut frame_deadline: Option<tokio::time::Instant> = None;
    // Last tab title written to the terminal. Starts empty so the first
    // iteration writes the initial title.
    let mut last_title = String::new();
    // Drives spinner animation: wakes at the earliest next frame change
    // across the spinners currently animating. `None` when none are. Armed
    // after each draw, before it is ever read.
    let mut spinner_wake;
    // Drives the chat scrollbar: wakes for the next repeat of a held track
    // press, or once for the idle fade. `None` while the loop can stay asleep.
    let mut bar_wake;
    // Drives the sidebar's peak/off-peak countdown: the line follows the wall
    // clock, so it wakes on its own interval while a catalog schedule governs
    // the active model. `None` otherwise. Armed by [`arm_peak_wake`], which
    // keeps a pending deadline instead of re-deriving it on every draw.
    let mut peak_wake: Option<Instant> = None;
    // Session picker list refresh: while the picker is open the list is
    // re-fetched periodically so lock states stay live.
    let mut picker_wake;
    const PICKER_REFRESH: Duration = Duration::from_secs(2);

    let session_id = 'render_loop: loop {
        sync_window_title(
            rat.backend_mut().terminal_mut(),
            &mut last_title,
            &app.window_title(),
        )?;

        // Resize first so the layout pass sees the area the paint pass will,
        // then lay every model out for that area: the chat settles its
        // viewport, caches and scroll, and the popups their list heights. The
        // paint pass that follows is read-only.
        rat.autoresize()?;
        let area: Rect = rat.size()?.into();
        app.layout(area);
        let frame = rat.draw(|frame| app.view(frame, frame.area()))?;
        last_draw = Instant::now();

        // Spinners advance on wall-clock time, so waking at each earliest
        // frame boundary keeps every spinner at its own frame rate; the
        // fullscreen scenes animate off the same clock, and the loop takes
        // whichever comes first.
        spinner_wake = [
            spinner::next_wake(app.active_spinners()),
            app.animation_wake(),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|until| tokio::time::Instant::now() + until);
        bar_wake = app
            .scrollbar_wake()
            .map(|until| tokio::time::Instant::now() + until);
        peak_wake = arm_peak_wake(Instant::now(), app.peak_wake(), peak_wake);
        picker_wake = app
            .session_picker
            .open
            .then(|| tokio::time::Instant::now() + PICKER_REFRESH);

        // Media transmissions (kitty) and placed graphics (sixel/iTerm2 in
        // the fullscreen viewer) reach the terminal between frames, never
        // through the cell diff. The pass also fills the render entries
        // paint reads from (at this frame's width): paint stays pure. A
        // draw that delivered a payload is immediately followed by one
        // empty-diff draw: the terminal then re-renders its grid with the
        // now-transmitted graphic in place.
        if app.after_frame(frame.area, rat.backend_mut().terminal_mut())? {
            continue;
        }

        'event_listening: loop {
            // Effects the App cannot carry out itself because they need the
            // cores: spawning a tab, or stopping one.
            let mut deferred: Vec<AppEffect> = Vec::new();
            let changed = tokio::select! {
                // Flush the armed frame timer: a coalesced frame is due.
                // The `if` guard only disables polling — the future
                // expression is still evaluated, so handle `None` here.
                _ = async {
                    if let Some(deadline) = frame_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if frame_deadline.is_some() => {
                    // Deadline elapsed — draw the coalesced frame.
                    frame_deadline = None;
                    break 'event_listening;
                }
                // Spinner wake: redraw when the next in-progress frame is
                // due. The `if` guard only disables polling — the future
                // expression is still evaluated, so handle `None` here.
                _ = async {
                    if let Some(deadline) = spinner_wake {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if spinner_wake.is_some() => {
                    // Consumed; re-armed from the current state after the
                    // next draw. The wake becomes a message so the animated
                    // models refresh through their `update` paths.
                    spinner_wake = None;
                    apply_msg(
                        &mut app,
                        rat.backend_mut().terminal_mut(),
                        Some(AppMessage::SpinnerUpdate),
                        &mut deferred,
                    )
                }
                // Scrollbar wake: repeat a held track press, or repaint the
                // bar out once its idle fade is due.
                _ = async {
                    if let Some(deadline) = bar_wake {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if bar_wake.is_some() => {
                    bar_wake = None;
                    apply_msg(
                        &mut app,
                        rat.backend_mut().terminal_mut(),
                        Some(AppMessage::ScrollbarTick),
                        &mut deferred,
                    )
                }
                _ = async {
                    if let Some(deadline) = picker_wake {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if picker_wake.is_some() => {
                    picker_wake = Some(tokio::time::Instant::now() + PICKER_REFRESH);
                    apply_msg(
                        &mut app,
                        rat.backend_mut().terminal_mut(),
                        Some(AppMessage::PickerRefresh),
                        &mut deferred,
                    )
                }
                // Peak/off-peak countdown wake: the sidebar's "Peak ends in …"
                // line is derived from the wall clock, so it is refreshed on
                // its own interval while a schedule is installed.
                _ = async {
                    if let Some(deadline) = peak_wake {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if peak_wake.is_some() => {
                    peak_wake = None;
                    apply_msg(
                        &mut app,
                        rat.backend_mut().terminal_mut(),
                        Some(AppMessage::PeakTick),
                        &mut deferred,
                    )
                }
                // Terminal event — draws under the same frame budget as core
                // events; when idle the budget has already elapsed, so keys
                // still render immediately.
                ev = event_stream.next() => {
                    let Some(ev_result) = ev else { break 'render_loop app.session.session_id; };
                    let term_ev = ev_result?;
                    input_trace::record(&term_ev);
                    let msg = app.map_event(Event::Terminal(term_ev));
                    apply_msg(
                        &mut app,
                        rat.backend_mut().terminal_mut(),
                        msg,
                        &mut deferred,
                    )
                }
                // Core event — drain all already-queued core events as one batch.
                // From any tab, already-queued ones drained as one batch, and
                // tagged with the tab whose core produced it — so a background
                // agent's stream keeps filling its own chat pane.
                ev = cores.events.next() => {
                    let Some((tab, event)) = ev else {
                        // Every core is gone: nothing is left to drive.
                        break 'render_loop app.session.session_id;
                    };
                    let msg = app.map_event(Event::Core { tab, event });
                    apply_msg(
                        &mut app,
                        rat.backend_mut().terminal_mut(),
                        msg,
                        &mut deferred,
                    )
                }
                // Git branch watcher — one tab's `.git/HEAD` was touched (a
                // checkout or branch switch elsewhere), so that tab's sidebar
                // re-reads its own branch label.
                tab = cores.branches.next(), if !cores.branches.is_empty() => {
                    let Some(tab) = tab else { break 'render_loop app.session.session_id };
                    apply_msg(
                        &mut app,
                        rat.backend_mut().terminal_mut(),
                        Some(AppMessage::Tab {
                            tab,
                            msg: Box::new(AppMessage::BranchChanged),
                        }),
                        &mut deferred,
                    )
                }
            };

            if app.quit_requested() {
                break 'render_loop app.session.session_id;
            }

            for effect in deferred.drain(..) {
                apply_loop_effect(
                    &mut app,
                    &mut cores,
                    rat.backend_mut().terminal_mut(),
                    effect,
                )
                .await;
            }

            if !changed {
                // Nothing changed — keep listening without redrawing.
                continue;
            }

            // One draw decision for every event kind.
            match frame_budget {
                None => {
                    // No cap — draw every state change.
                    frame_deadline = None;
                    break 'event_listening;
                }
                Some(budget) => {
                    if last_draw.elapsed() >= budget {
                        // Budget satisfied — draw now.
                        frame_deadline = None;
                        break 'event_listening;
                    }
                    // Arm a deadline at the earliest frame the budget allows
                    // and keep coalescing events until it fires. The deadline
                    // anchors on the last draw, so re-arming during a burst
                    // never pushes it later.
                    frame_deadline = Some(tokio::time::Instant::from_std(last_draw + budget));
                }
            }
        }
    };

    // Empty the terminal's kitty image cache: images the session displayed
    // outlive the process otherwise.
    app.write_kitty_shutdown_deletes(rat.backend_mut().terminal_mut())?;
    Ok((session_id, cores))
}

/// Runs an effect that needs the cores.
///
/// Neither arm can fail the loop: a tab that will not open is a message to the
/// user, and a core that will not stop is already on its way out (the process is
/// holding no other reference to it).
async fn apply_loop_effect(
    app: &mut App,
    cores: &mut Cores,
    terminal: &mut PlatformTerminal,
    effect: AppEffect,
) {
    // The two arms below report back through `apply_msg`, which can itself defer
    // an effect; nothing either arm reports asks for a core, so the sink is
    // discarded rather than drained.
    let mut sink = Vec::new();
    match effect {
        AppEffect::SpawnTab { path, worktree } => {
            // No path means "the same workspace as the tab I am looking at".
            let root = path.unwrap_or_else(|| app.active_root());
            match cores
                .spawner
                .spawn(&root, worktree.as_deref(), StartupSession::None)
                .await
            {
                Ok(core) => {
                    let cmd_tx = core.cmd_tx.clone();
                    let root = core.root().to_path_buf();
                    let project_root = core.project_root().to_path_buf();
                    let worktree = core.worktree().map(str::to_string);
                    // The tab has to exist before its core's first events are
                    // dispatched, or they would be dropped for naming a tab
                    // nothing knows. Registering the stream afterwards is safe:
                    // the events are already queued in the channel.
                    apply_msg(
                        app,
                        terminal,
                        Some(AppMessage::TabOpened {
                            root,
                            project_root,
                            worktree,
                            cmd_tx,
                        }),
                        &mut sink,
                    );
                    match app.take_opened_tab() {
                        Some(id) => {
                            cores.add(id, core);
                        }
                        // The App refused the tab it just asked for; a core with
                        // no tab behind it has nothing to drive.
                        None => {
                            let _ = core.shutdown().await;
                        }
                    }
                }
                Err(error) => {
                    apply_msg(
                        app,
                        terminal,
                        Some(AppMessage::TabOpenFailed { root, error }),
                        &mut sink,
                    );
                }
            }
        }
        AppEffect::CloseTab { id } => {
            // Dropping the App's sender for the tab first: the core's select loop
            // only sees its channel close once every clone is gone, and the App
            // hands the screen to a neighbour as part of closing.
            apply_msg(app, terminal, Some(AppMessage::TabClosed { id }), &mut sink);
            let _ = cores.close(id).await;
        }
        _ => {}
    }
}

/// Arms the peak/off-peak countdown's wake deadline.
///
/// The deadline is anchored when it is first armed and then kept across draws
/// until it fires. Re-deriving `now + PEAK_REFRESH` after every draw would let
/// any faster wake push it back forever: the busy spinner redraws every ~70 ms
/// while a turn runs (and the open session picker every 2 s), so the countdown
/// would never be due and the "Peak ends in …" line would freeze for the whole
/// turn. A withdrawn schedule — the model switched to one with no peak windows
/// — disarms it.
fn arm_peak_wake(
    now: Instant,
    interval: Option<Duration>,
    armed: Option<Instant>,
) -> Option<Instant> {
    match (interval, armed) {
        (Some(_), Some(armed)) => Some(armed),
        (Some(interval), None) => Some(now + interval),
        (None, _) => None,
    }
}

/// Apply a mapped message, recording a quit request on `AppEffect::Quit`,
/// writing `AppEffect::CopyToClipboard` as OSC 52 (the render loop owns the
/// terminal), re-querying the background color for
/// `AppEffect::QueryBackground`, and launching the browser for
/// `AppEffect::OpenBrowser`. The queued notifications are drained afterwards.
/// Applies a mapped message and returns whether the app changed.
///
/// Effects the App can carry out are handled here, because the loop owns the
/// terminal they write to. The ones that need the cores — spawning or stopping a
/// tab — are pushed onto `deferred` for the loop to run once the select has
/// resolved (see [`apply_loop_effect`]).
fn apply_msg(
    app: &mut App,
    terminal: &mut PlatformTerminal,
    msg: Option<AppMessage>,
    deferred: &mut Vec<AppEffect>,
) -> bool {
    if let Some(msg) = msg {
        for effect in app.update(msg) {
            match effect {
                AppEffect::Quit => app.mark_quit(),
                AppEffect::CopyToClipboard(text) => {
                    let _ = write!(terminal, "{}", escape::set_clipboard(&text));
                    let _ = terminal.flush();
                }
                AppEffect::OpenBrowser(url) => auth::open_in_browser(&url),
                AppEffect::QueryBackground => {
                    let _ = write!(terminal, "{}", escape::query_background_color());
                    let _ = terminal.flush();
                }
                effect @ (AppEffect::SpawnTab { .. } | AppEffect::CloseTab { .. }) => {
                    deferred.push(effect)
                }
                AppEffect::Notify { body, sounds } => {
                    if let Some(body) = body {
                        let _ = write!(terminal, "{}", escape::notify(&body));
                        let _ = terminal.flush();
                    }
                    // An empty list is a notice with no sound to play; the
                    // first candidate that exists is the one heard.
                    notify::play_sound(&sounds);
                }
            }
        }
        true
    } else {
        false
    }
}

/// Write the OSC 2 tab title escape when the desired title differs from the
/// last written one. The render loop owns the terminal, so app-driven title
/// changes are applied here rather than from `update`.
fn sync_window_title<W: io::Write>(
    terminal: &mut W,
    last: &mut String,
    title: &str,
) -> io::Result<()> {
    if *last != title {
        write!(terminal, "{}", escape::set_window_title(title))?;
        terminal.flush()?;
        last.clear();
        last.push_str(title);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
