use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use shuvarie_db::{LockAcquire, SESSION_LOCK_HEARTBEAT_MS, Store};
use shuvarie_llm::{ChatMsg, DeviceCodeHandler, FileChange, ProviderClient, TokenUsage};

use crate::command::Command;
use crate::core_task::steer::SteerSignal;
use crate::embeddings::{self, EmbeddingSetup};
use crate::event::{Event, SideQuestionEvent};
use crate::passphrase::{PassphraseGate, PassphraseRequest};
use crate::permissions::{
    Access, AskScope, DenyCut, PermissionAnswer, PermissionGate, PermissionRequest,
};
use crate::question::{AnswerResponse, QuestionGate, QuestionRequest};
use crate::session::{Continuation, ResumePlan, Session};
use crate::shell::Shell;
use crate::tool_record::SubagentItem;
use shuvarie_config::Config;
use shuvarie_config::{
    Category, Connections, ProviderConfig, SettingEdit, SettingsScope, SettingsSnapshot,
    TitleConfig, TrustGrants,
};

mod steer;
#[cfg(test)]
mod tests;

/// A pending permission ask: the side-question fork that owns it (`None` for
/// the main turn) and the responder the core answers through.
type PendingPermission = (Option<u64>, oneshot::Sender<PermissionAnswer>);

/// A pending GPG passphrase prompt: its side-question fork (`None` for the
/// main turn) and the responder.
type PendingPassphrase = (Option<u64>, oneshot::Sender<Option<String>>);

/// One `/btw` side-question run: the control handle that asks the run to stop
/// at its next boundary and the task forwarding its events.
struct SideRun {
    flow: shuvarie_llm::FlowControl,
    task: tokio::task::JoinHandle<()>,
}

/// How a streamed turn ended, reported back to the run loop so it can decide
/// whether to auto-continue after a context overflow.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StreamOutcome {
    /// The turn completed normally (or was cancelled).
    Finished,
    /// The turn was cut at an action boundary so a queued steered prompt
    /// could take over. The partial output is persisted as interrupted.
    Preempted,
    /// The turn was stopped because the context budget overflowed. `compacted`
    /// is true when the session history was successfully summarized so the
    /// next turn can continue with `[summary, tail]`.
    Overflowed { compacted: bool },
    /// The run was stopped cooperatively through its flow control (a user
    /// cancel). The partial turn is persisted as interrupted and no retry is
    /// scheduled.
    Cancelled,
    /// The turn failed with an error that schedules the timeout retry (a
    /// connection failure, provider API error, malformed tool call, worker
    /// failure, ...). The run loop resumes the turn after a backoff, up to
    /// `[retry].max-retries`; on exhaustion the error surfaces as
    /// `StreamError`. `progressed` is whether the attempt got anywhere before
    /// it died (see [`shows_progress`]): the retry budget is a chain of
    /// back-to-back failures, so an attempt that got going ends the chain its
    /// predecessors were on.
    RetryableFailure {
        reason: String,
        message: String,
        progressed: bool,
    },
}

/// How a resumed turn picks up after an interrupted attempt.
///
/// The mode decides what the *pane* shows, never what the model is asked or
/// which reply row the answer lands in: [`ResumePlan::of`] derives the request
/// for both. A retry keeps the pane's in-flight turn (the attempt was never
/// committed as interrupted), so the resumed output appends to it; an overflow
/// changed the history under the turn, so the pane reloads the compacted
/// session first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeMode {
    /// A turn retry after a connection/provider failure: the resumed attempt
    /// continues the interrupted reply row in place ([`Continuation`]) and the
    /// pane keeps its in-flight turn, so the retry looks like the cut attempt
    /// never stopped.
    TurnRetry,
    /// An auto-continue after a context overflow: compaction changed the
    /// history under the turn, so the pane reloads the compacted session and
    /// the resumed attempt still fills the interrupted reply row.
    Overflow,
}

/// A scheduled turn retry: when it fires plus the original error
/// message (re-emitted as `StreamError` if the user cancels the wait).
struct PendingRetry {
    deadline: tokio::time::Instant,
    message: String,
}

/// Escalating retry delay schedule: 3s, 5s, 10s, 20s, 30s, then 60s for
/// every further attempt.
struct RetrySchedule;

impl RetrySchedule {
    const DELAYS_SECS: [u64; 5] = [3, 5, 10, 20, 30];
    const MAX_DELAY_SECS: u64 = 60;

    fn delay_secs(attempt: usize) -> u64 {
        Self::DELAYS_SECS
            .get(attempt.saturating_sub(1))
            .copied()
            .unwrap_or(Self::MAX_DELAY_SECS)
    }
}

/// Which turn action the main stream is currently in, tracked so a steered
/// prompt can cut in when the running action completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionPhase {
    /// Nothing streamed yet this turn: the first action cannot be preempted.
    Fresh,
    /// A reasoning segment is streaming.
    Thinking,
    /// Text deltas are streaming.
    Text,
    /// A tool batch is running (some calls started, results pending).
    Tools,
    /// The last action completed — the whole tool batch settled and surfaced
    /// its results. The next main-stream item starting any action is the
    /// boundary at which a queued steered prompt dispatches.
    Between,
}

/// Whether the agent loop is occupied: a live stream or a scheduled
/// turn retry. Steered prompts queue while this is true.
fn is_busy(ctx: &CoreCtx, pending_retry: Option<&PendingRetry>) -> bool {
    ctx.active_stream.as_ref().is_some_and(|h| !h.is_finished()) || pending_retry.is_some()
}

/// Switches the active session's scene: refuses while a turn is busy, while
/// the name does not resolve to a configured scene (`None` = the built-in
/// Default, always switchable via its hard-coded interlude), and — once the
/// session has messages — for configured scenes without an interlude: the
/// injected prompt is what tells the model the scene changed, so an
/// interlude-less scene can only start a session. A switch before the first
/// message picks the scene the session will start under (recording it even
/// when no session exists yet). Only the in-memory scene moves here: the DB
/// persist is deferred to the first request under the new scene, which is
/// also where the interlude is injected once (`self_replay_send`). Reports
/// `SceneChanged`.
async fn switch_scene(
    ctx: &mut CoreCtx,
    pending_retry: Option<&PendingRetry>,
    name: Option<String>,
) -> Option<String> {
    if is_busy(ctx, pending_retry) {
        return Some("a turn is in flight; wait for it to finish".to_string());
    }
    let switchable = match &name {
        Some(name) => match ctx.scenes.scene(name) {
            Some(config) => crate::scenes::is_switchable(config),
            None => return Some(format!("unknown scene `{name}`")),
        },
        // The built-in default scene carries the hard-coded default interlude.
        None => true,
    };
    let Some(s) = &ctx.session else {
        // Before the first turn: only a concrete scene needs recording — an
        // unpicked session would apply `scenes.default` at its first turn.
        let scene = name?;
        let session = Arc::new(Mutex::new(Session::new()));
        session.lock().await.scene = Some(scene.clone());
        ctx.session = Some(session);
        let _ = ctx.event_tx.send(Event::SessionStarted).await;
        let _ = ctx
            .event_tx
            .send(Event::SceneChanged { name: Some(scene) })
            .await;
        return None;
    };
    let (current, has_messages) = {
        let guard = s.lock().await;
        (guard.scene.clone(), !guard.messages.is_empty())
    };
    if current == name {
        return None;
    }
    if has_messages && !switchable {
        let name = name.expect("an unswitchable scene is configured");
        return Some(format!(
            "scene `{name}` has no interlude; it cannot be entered mid-session"
        ));
    }
    {
        let mut guard = s.lock().await;
        guard.scene = name.clone();
    }
    let _ = ctx.event_tx.send(Event::SceneChanged { name }).await;
    None
}

/// Decide the next turn-retry step: `None` when retrying is disabled
/// (`max_retries == 0`) or the cap is reached (give up), otherwise the
/// 1-based attempt number and its delay.
fn next_turn_retry(attempts_so_far: usize, max_retries: usize) -> Option<(usize, u64)> {
    let attempt = attempts_so_far.checked_add(1)?;
    if attempt > max_retries {
        return None;
    }
    Some((attempt, RetrySchedule::delay_secs(attempt)))
}

/// Whether a stream item is the attempt getting somewhere: text or reasoning it
/// streamed, a tool call or its result, a live shell chunk, a request that
/// completed. `Overflow`/`Error` are the attempt ending instead, and an empty
/// text or reasoning item reports nothing that happened.
fn shows_progress(item: &shuvarie_llm::StreamItem) -> bool {
    match item {
        shuvarie_llm::StreamItem::Delta { text, .. }
        | shuvarie_llm::StreamItem::Reasoning { text, .. } => !text.is_empty(),
        shuvarie_llm::StreamItem::ToolStart { .. }
        | shuvarie_llm::StreamItem::ToolResult { .. }
        | shuvarie_llm::StreamItem::ToolFileChange { .. }
        | shuvarie_llm::StreamItem::ToolWaiting { .. }
        | shuvarie_llm::StreamItem::SubagentStart { .. }
        | shuvarie_llm::StreamItem::ShellOutput { .. }
        | shuvarie_llm::StreamItem::Usage { .. }
        | shuvarie_llm::StreamItem::Done { .. } => true,
        shuvarie_llm::StreamItem::Overflow
        | shuvarie_llm::StreamItem::Cancelled { .. }
        | shuvarie_llm::StreamItem::Error { .. } => false,
    }
}

/// Which session (if any) to load when the core task starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartupSession {
    #[default]
    None,
    /// Resume the most recently updated session (`-c` / `--current`).
    MostRecent,
    /// Resume the session with the given UUID (`-s` / `--session`).
    Session(uuid::Uuid),
}

/// Shared state owned by the core task's run loop, threaded through the
/// turn-streaming helpers. Bundles the long-lived run-loop state plus the
/// per-turn parameters derived once from config, so the helpers take a single
/// `&mut CoreCtx` instead of a long parameter list.
struct CoreCtx {
    store: Store,
    connections: Connections,
    clients: HashMap<String, ProviderClient>,
    embedding_setup: Option<EmbeddingSetup>,
    lsp: std::sync::Arc<tokio::sync::Mutex<shuvarie_lsp::LspManager>>,
    /// The configured MCP servers; connected lazily on first use, tools
    /// bridged into the roster per turn.
    mcp: shuvarie_mcp::SharedMcpManager,
    active_stream: Option<AbortHandle>,
    /// Control handle of the run behind `active_stream`: a user cancel asks it
    /// to stop at the next boundary, and only falls back to aborting the task
    /// when the run does not reach one.
    flow: Option<shuvarie_llm::FlowControl>,
    /// The `/btw` side-question runs, keyed by the fork id the TUI assigned:
    /// detached forks whose output goes only to their own tab. They never
    /// touch `session`, `store`, `turn_state`, or `active_stream`, and several
    /// may run at once (one per side-question tab).
    side_runs: HashMap<u64, SideRun>,
    turn_state: Option<Arc<Mutex<TurnState>>>,
    /// Wall clock of the turn being dispatched: set when a new user turn is
    /// accepted ([`CoreCtx::start_user_turn`]) so the spawned turn's
    /// [`TurnState`] records the whole turn's duration — and deliberately left
    /// in place across a retry's resume, so a retried turn's reply row still
    /// covers the attempts that failed before it.
    turn_started: Option<std::time::Instant>,
    event_tx: Sender<Event>,
    stream_done_tx: Sender<StreamOutcome>,
    question_tx: Sender<QuestionRequest>,
    passphrase_tx: Sender<PassphraseRequest>,
    access: Access,
    /// The decision service: the configured decisions and shell checks, plus
    /// the System One connection that answers them. Held here as well as on
    /// `Access` so option ranking and the `decide` tool can reach it without
    /// going through the permission engine.
    decisions: std::sync::Arc<crate::decisions::Decisions>,
    config: Config,
    /// The workspace trust decision made at startup: which categories load.
    trust: TrustGrants,
    workspace_root: PathBuf,
    shell: Shell,
    /// Whether `Event::ContextLoaded` was already sent for the current
    /// session; context files are announced once per chat, not per request.
    context_announced: bool,
    skills: crate::skills::Skills,
    session: Option<Arc<Mutex<Session>>>,
    locked_session: Option<uuid::Uuid>,
    manager_turns: usize,
    worker_turns: usize,
    max_output_chars: usize,
    max_output_bytes: usize,
    /// `store`/`load` behind a codemode script. The session's, not a turn's, so
    /// keys a chat's scripts write stay readable to the next script in it. In
    /// memory only; see `docs/designs/codemode.md`.
    codemode_store: std::sync::Arc<shuvarie_codemode::Store>,
    steer: SteerSignal,
    /// Headless (non-interactive) mode, set by [`Command::SetHeadless`] for
    /// `shuvarie run`: the `question` tool is dropped from every turn's roster
    /// and the system preamble tells the model to pick the best option itself.
    headless: bool,
    /// The configured scene set (config chain + `scene.d` drop-ins).
    scenes: shuvarie_config::ScenesConfig,
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    config: Config,
    connections: Connections,
    store: Store,
    startup: StartupSession,
    config_path: Option<PathBuf>,
    connections_path: Option<PathBuf>,
    permissions: Arc<crate::permissions::Permissions>,
    trust: TrustGrants,
    scene_set: shuvarie_config::SceneSet,
    mut cmd_rx: Receiver<Command>,
    event_tx: Sender<Event>,
) {
    let store = store.with_client_id(uuid::Uuid::now_v7().to_string());
    let mut semantic_search: Option<AbortHandle> = None;
    let (stream_done_tx, mut stream_done_rx) = tokio::sync::mpsc::channel::<StreamOutcome>(1);
    let mut overflow_retries: usize = 0;
    const MAX_OVERFLOW_RETRIES: usize = 3;

    // Turn-failure auto-retry state: consecutive turn errors within one retry
    // chain, plus the currently scheduled wait (if any). The chain only ever
    // covers failures with no progress between them — an attempt that got going
    // ends it (see `StreamOutcome::RetryableFailure`), so a long turn that keeps
    // making progress never spends its whole budget on one flaky window.
    let mut turn_retries: usize = 0;
    let mut pending_retry: Option<PendingRetry> = None;
    // A cooperative cancel's grace: the run gets this long to reach a hook
    // boundary and persist itself before the task is aborted outright.
    const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_millis(250);
    let mut cancel_deadline: Option<tokio::time::Instant> = None;

    // Steered prompts: submissions made while the agent loop is busy. Queued
    // in order; the front is dispatched as the next user turn at the next
    // completed action boundary of the active stream (after a tool batch
    // settles or after a thinking/text segment — the stream task then cuts
    // the turn), when the turn finishes, or when it is cancelled. The back is
    // what Alt+Up recalls (its model override and attachments are dropped
    // there — the recalled text is re-submitted by the user).
    let mut steered: Vec<SteeredPrompt> = Vec::new();
    let steer = SteerSignal::default();

    let (question_tx, mut question_rx) = tokio::sync::mpsc::channel::<QuestionRequest>(8);
    let mut pending_questions: HashMap<u64, oneshot::Sender<AnswerResponse>> = HashMap::new();
    let mut next_question_id: u64 = 0;

    // Permission asks from the gated tools (`ask` verdicts): forwarded to
    // the TUI as `Event::PermissionRequested`, resolved by
    // `Command::PermissionDecide`.
    let (permission_tx, mut permission_rx) = tokio::sync::mpsc::channel::<PermissionRequest>(8);
    let mut pending_permissions: HashMap<u64, PendingPermission> = HashMap::new();
    let mut next_permission_id: u64 = 0;

    // GPG loopback passphrase prompts from `run_shell` children: forwarded to
    // the TUI as `Event::PassphraseRequested`, resolved by
    // `Command::PassphraseAnswer`.
    let (passphrase_tx, mut passphrase_rx) = tokio::sync::mpsc::channel::<PassphraseRequest>(8);
    let mut pending_passphrases: HashMap<u64, PendingPassphrase> = HashMap::new();
    let mut next_passphrase_id: u64 = 0;
    // Decision models sit beside the completion path, not on it: compile the
    // configured decisions, the shell checks that consult them, and their own
    // System One connection once. Anything that would stop a check from
    // running is surfaced as a startup warning and leaves the check following
    // its own `on-error` policy — a configured check must not silently
    // disappear, since that would quietly widen access.
    let decisions = std::sync::Arc::new(crate::decisions::Decisions::build(&config, &connections));
    for problem in decisions.problems() {
        let _ = event_tx
            .send(Event::ShellWarning {
                message: format!("decision models: {problem}"),
            })
            .await;
    }
    // The workspace every tool resolves against: the one the permission rules
    // were compiled for, not the process cwd. That is what lets one process
    // host several core tasks in different directories (one per TUI tab); the
    // spawner builds `permissions` for the tab's root. Captured before the
    // rules move into the access handle.
    let workspace_root = permissions.workspace_root().to_path_buf();
    let access = Access::new(
        permissions,
        PermissionGate::new(permission_tx),
        DenyCut::default(),
    )
    .with_decisions(std::sync::Arc::clone(&decisions));

    // Bash-mode (`!`) runs, routed back to the TUI by id.
    let mut next_bash_id: u64 = 0;

    // The `/attach` fuzzy finder's file list: one cached walk per searched
    // directory. The popup asks per keystroke, so the tree walk must happen
    // once per directory rather than once per query, and moving the finder to
    // another directory rebuilds it.
    let mut attach_index: Option<crate::attachments::AttachmentIndex> = None;

    let mut clients: HashMap<String, ProviderClient> = HashMap::new();
    // Register the configured registries (built-in first, then the custom
    // `[registries]` ones) before anything reads the catalog.
    crate::catalog::init(&config.registries);
    // The built-in registry reads its catalog from the local save file, so seed
    // it before anything (clients, pricing, context, embeddings) looks a model
    // up: a missing save syncs from the hosted registry, and falls back to
    // Selune's bundled catalog when that fetch fails. Bounded like the refresh
    // below — a slow catalog lands in the save whenever its fetch finishes,
    // after the application has already started on the bundled copy. A failure
    // is recorded on the registry, where the selectors report it beside the
    // providers the save holds; nothing is announced as an event, so the
    // startup event sequence stays what the TUI expects.
    let seeded = tokio::task::spawn_blocking(crate::catalog::seed_selune_local);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), seeded).await;
    // Refresh registries that prefer the remote catalog before wiring up
    // clients, so pricing/context/embedding lookups see fresh data. Only
    // registries with an online source and `remote-first` set: the
    // offline-first default skips the fetch (the popups sync on demand via
    // Ctrl+O), and a disabled registry is not registered at all. All fetches
    // run at once, bounded so an unreachable catalog never blocks startup.
    let remote_first_ids = crate::catalog::remote_first_ids();
    if !remote_first_ids.is_empty() {
        let refreshes = remote_first_ids
            .into_iter()
            .map(|registry| {
                tokio::task::spawn_blocking(move || crate::catalog::refresh_registry(&registry))
            })
            .collect::<Vec<_>>();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures_util::future::join_all(refreshes),
        )
        .await;
    }
    let embedding_setup = embeddings::setup(&config, &connections, &mut clients, &event_tx);
    if let Some(setup) = embedding_setup.clone() {
        let store_backfill = store.clone();
        tokio::spawn(async move {
            embeddings::backfill(&mut store_backfill.clone(), &setup).await;
        });
    }

    let lsp_config = crate::lsp_manager::lsp_config_from_repr(&config.lsp);
    let lsp = std::sync::Arc::new(tokio::sync::Mutex::new(shuvarie_lsp::LspManager::new(
        workspace_root.clone(),
        lsp_config.enabled,
        lsp_config.resolve(),
    )));
    let mcp = crate::mcp_manager::mcp_manager(&config.tools.mcp);
    let mut lsp_pump_tick = tokio::time::interval(std::time::Duration::from_millis(500));
    lsp_pump_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Don't fire immediately on the first tick.
    lsp_pump_tick.reset();

    let mut lock_beat =
        tokio::time::interval(std::time::Duration::from_millis(SESSION_LOCK_HEARTBEAT_MS));
    lock_beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    lock_beat.reset();

    let skills = crate::skills::Skills::load(&workspace_root, &config.skills, &trust)
        .with_builtins(config.codemode.is_possible());
    let _ = event_tx
        .send(Event::SkillsLoaded {
            skills: skills.skills.clone(),
            warnings: skills.warnings.clone(),
        })
        .await;

    let custom_commands = crate::custom_commands::CustomCommands::load(&workspace_root);
    let _ = event_tx
        .send(Event::CustomCommandsLoaded {
            commands: custom_commands.commands.clone(),
            warnings: custom_commands.warnings.clone(),
        })
        .await;

    let shell_resolution = crate::shell::resolve(config.shell.path.as_deref());
    if let Some(warning) = shell_resolution.warning {
        let _ = event_tx
            .send(Event::ShellWarning { message: warning })
            .await;
    }
    let shell = shell_resolution.shell;

    // The builtin scenes form the bottom layer: a configured scene of the
    // same name merges field-wise over its builtin (an override overrides
    // only the fields it sets), any other name joins on top of them.
    let scene_set = {
        let mut scenes = crate::scenes::builtin_set();
        scenes.stack(scene_set.scenes);
        shuvarie_config::SceneSet {
            scenes,
            warnings: scene_set.warnings,
        }
    };

    let scene_list = {
        let mut entries = vec![crate::scenes::SceneListEntry {
            id: None,
            name: crate::scenes::DEFAULT_SCENE_NAME.to_string(),
            description: Some(crate::scenes::DEFAULT_SCENE_DESCRIPTION.to_string()),
            switchable: true,
        }];
        for (name, scene) in &scene_set.scenes.scenes {
            entries.push(crate::scenes::SceneListEntry {
                id: Some(name.clone()),
                name: name.clone(),
                description: scene.description.clone(),
                switchable: crate::scenes::is_switchable(scene),
            });
        }
        entries
    };
    let _ = event_tx
        .send(Event::ScenesLoaded {
            scenes: scene_list,
            default: scene_set.scenes.default.clone(),
            warnings: scene_set.warnings,
        })
        .await;

    // Seed the sidebar's MCP section: every configured server shows as
    // `Configured` until its first connect (no I/O here — just the specs).
    let _ = event_tx
        .send(Event::McpStatus {
            servers: mcp.lock().await.status_snapshot(),
        })
        .await;

    let manager_turns = config.agent.effective_max_turns();
    let worker_turns = config.agent.effective_worker_max_turns();
    let max_output_chars = config.context.tool_output_max_chars;
    let max_output_bytes = config.context.tool_output_max_bytes;
    let mut ctx = CoreCtx {
        store,
        connections,
        clients,
        embedding_setup,
        lsp,
        mcp,
        active_stream: None,
        flow: None,
        side_runs: HashMap::new(),
        turn_state: None,
        turn_started: None,
        event_tx,
        stream_done_tx,
        question_tx,
        passphrase_tx,
        access,
        decisions,
        config,
        trust,
        workspace_root,
        shell,
        context_announced: false,
        skills,
        session: None,
        locked_session: None,
        manager_turns,
        worker_turns,
        max_output_chars,
        max_output_bytes,
        codemode_store: std::sync::Arc::new(shuvarie_codemode::Store::new()),
        steer,
        headless: false,
        scenes: scene_set.scenes,
    };
    load_startup_session(
        &mut ctx.store,
        &mut ctx.session,
        &mut ctx.locked_session,
        &ctx.event_tx,
        startup,
    )
    .await;

    loop {
        let retry_deadline = pending_retry.as_ref().map(|p| p.deadline);
        let cancel_at = cancel_deadline;
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    // The command channel closed (the TUI exited): a turn still
                    // in flight is persisted as interrupted instead of being
                    // dropped with the task. A turn already inside a terminal
                    // sequence is left to land — bounded, so a wedged worker
                    // cannot hold shutdown forever.
                    stop_all_side_questions(&mut ctx).await;
                    let aborted = cut_running_stream(
                        &mut ctx,
                        &mut pending_questions,
                        &mut pending_permissions,
                        &mut pending_passphrases,
                    )
                    .await;
                    if !aborted && ctx.active_stream.is_some() {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            stream_done_rx.recv(),
                        )
                        .await;
                    }
                    break;
                };
                match cmd {
                    Command::Ping => {
                        let _ = ctx.event_tx.send(Event::Pong).await;
                    }
                    Command::SetHeadless => {
                        ctx.headless = true;
                    }
                    Command::SyncRegistry { registry, source } => {
                        let registry_id = registry.clone();
                        let fetch = tokio::task::spawn_blocking(move || {
                            crate::catalog::sync_registry(&registry, source)
                        });
                        let outcome =
                            match tokio::time::timeout(std::time::Duration::from_secs(15), fetch)
                                .await
                            {
                                Ok(Ok(Ok(providers))) => Ok(providers),
                                Ok(Ok(Err(error))) => Err(error),
                                Ok(Err(e)) => Err(e.to_string()),
                                Err(_) => Err("registry fetch timed out".to_string()),
                            };
                        let _ = match outcome {
                            Ok(providers) => {
                                ctx.event_tx
                                    .send(Event::RegistryLoaded {
                                        registry: registry_id,
                                        providers,
                                    })
                                    .await
                            }
                            Err(error) => ctx
                                .event_tx
                                .send(Event::RegistryError {
                                    registry: registry_id,
                                    error,
                                })
                                .await,
                        };
                    }
                    Command::ListModels { provider_name } => {
                        let client = match client_for(
                            &mut ctx.clients,
                            &mut ctx.connections,
                            &ctx.event_tx,
                            &provider_name,
                        ) {
                            Ok(c) => c,
                            Err(e) => {
                                let _ = ctx.event_tx
                                    .send(Event::ModelsError {
                                        provider_name,
                                        error: e,
                                    })
                                    .await;
                                continue;
                            }
                        };
                        match client.list_models().await {
                            Ok(mut models) => {
                                let providers = crate::catalog::providers();
                                let provider = ctx
                                    .connections
                                    .providers
                                    .get(&provider_name)
                                    .and_then(|pc| pc.catalog_id())
                                    .and_then(|id| crate::catalog::find_provider(&providers, id))
                                    .cloned();
                                if let Some(provider) = provider {
                                    for model in &mut models {
                                        crate::catalog::enrich(&provider, model);
                                    }
                                }
                                let _ = ctx.event_tx
                                    .send(Event::ModelsLoaded {
                                        provider_name,
                                        models,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx.event_tx
                                    .send(Event::ModelsError {
                                        provider_name,
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::AddProvider { id, config: pc } => {
                        ctx.connections.providers.insert(id.clone(), pc);
                        ctx.clients.remove(&id);
                        persist(
                            ConfigEdit::Unchanged,
                            &ctx.connections,
                            config_path.as_deref(),
                            connections_path.as_deref(),
                            &ctx.event_tx,
                        )
                        .await;
                    }
                    Command::SetDecisionProvider {
                        name,
                        api_key,
                        base_url,
                        model,
                    } => {
                        // The dialog owns both halves of the selection, so a
                        // re-run over an existing name edits that connection in
                        // place rather than adding a second one.
                        ctx.connections.decision_providers.insert(
                            name.clone(),
                            shuvarie_config::DecisionProviderConfig::new(api_key, base_url),
                        );
                        ctx.connections.decision = Some(shuvarie_config::DecisionActive {
                            provider: name,
                            model,
                        });
                        // Point the running service at the new connection, so a
                        // shell check starts working without a restart. A
                        // connection that cannot be used clears the live client
                        // and says why, rather than waiting to be discovered by
                        // the first command.
                        if let Err(error) = ctx.decisions.set_connection(&ctx.connections) {
                            let _ = ctx
                                .event_tx
                                .send(Event::ShellWarning {
                                    message: format!("decision models: {error}"),
                                })
                                .await;
                        }
                        persist(
                            ConfigEdit::Unchanged,
                            &ctx.connections,
                            config_path.as_deref(),
                            connections_path.as_deref(),
                            &ctx.event_tx,
                        )
                        .await;
                    }
                    Command::AuthProviderLogin { name } => {
                        handle_auth_provider_login(
                            name,
                            &ctx.connections.providers,
                            &ctx.clients,
                            &ctx.event_tx,
                        )
                        .await;
                    }
                    Command::RemoveProvider { name } => {
                        ctx.connections.providers.remove(&name);
                        ctx.clients.remove(&name);
                        if ctx.connections.active.as_ref().map(|a| a.provider.as_str())
                            == Some(name.as_str())
                        {
                            ctx.connections.active = None;
                        }
                        persist(
                            ConfigEdit::Unchanged,
                            &ctx.connections,
                            config_path.as_deref(),
                            connections_path.as_deref(),
                            &ctx.event_tx,
                        )
                        .await;
                    }
                    Command::SetActiveProvider { name } => {
                        if ctx.connections.providers.contains_key(&name) {
                            let active = ctx.connections.active.get_or_insert_with(|| {
                                shuvarie_config::Active {
                                    provider: name.clone(),
                                    model: None,
                                    variant: None,
                                }
                            });
                            active.provider = name.clone();
                            if !ctx.clients.contains_key(&name)
                                && let Some(pc) = ctx.connections.providers.get(&name)
                                && let Ok(client) = build_client(pc, &ctx.event_tx)
                            {
                                ctx.clients.insert(name.clone(), client);
                            }
                            persist(
                                ConfigEdit::Unchanged,
                                &ctx.connections,
                                config_path.as_deref(),
                                connections_path.as_deref(),
                                &ctx.event_tx,
                            )
                            .await;
                        }
                    }
                    Command::SetActiveModel { model } => {
                        if let Some(active) = ctx.connections.active.as_mut() {
                            active.model = Some(model);
                            active.variant = None;
                        }
                        persist(
                            ConfigEdit::Unchanged,
                            &ctx.connections,
                            config_path.as_deref(),
                            connections_path.as_deref(),
                            &ctx.event_tx,
                        )
                        .await;
                    }
                    Command::CycleVariant => {
                        let (provider, model, current) = match ctx.connections.active.as_ref() {
                            Some(active) => (
                                active.provider.clone(),
                                active.model.clone(),
                                active.variant.clone(),
                            ),
                            None => continue,
                        };
                        let next = ctx
                            .connections
                            .providers
                            .get(&provider)
                            .and_then(|pc| {
                                model.as_deref().and_then(|model| {
                                    crate::catalog::next_variant(pc, model, current.as_deref())
                                })
                            });
                        if let Some(next) = next {
                            if let Some(active) = ctx.connections.active.as_mut() {
                                active.variant = match next {
                                    crate::catalog::NextVariant::Set(variant) => Some(variant),
                                    crate::catalog::NextVariant::Default => None,
                                };
                            }
                            persist(
                                ConfigEdit::Unchanged,
                                &ctx.connections,
                                config_path.as_deref(),
                                connections_path.as_deref(),
                                &ctx.event_tx,
                            )
                            .await;
                        }
                    }
                    Command::SelectVariant { variant } => {
                        let Some(active) = ctx.connections.active.as_mut() else {
                            continue;
                        };
                        active.variant = variant;
                        persist(
                            ConfigEdit::Unchanged,
                            &ctx.connections,
                            config_path.as_deref(),
                            connections_path.as_deref(),
                            &ctx.event_tx,
                        )
                        .await;
                    }
                    Command::SetUiTheme { pref } => {
                        if ctx.config.ui.theme != pref {
                            ctx.config.ui.theme = pref.clone();
                            persist(
                                ConfigEdit::UiTheme(&pref),
                                &ctx.connections,
                                config_path.as_deref(),
                                connections_path.as_deref(),
                                &ctx.event_tx,
                            )
                            .await;
                        }
                    }
                    Command::SetCodemode {
                        enabled,
                        mode,
                        store,
                    } => {
                        let codemode = &mut ctx.config.codemode;
                        if codemode.enabled != enabled
                            || codemode.mode != mode
                            || codemode.store != store
                        {
                            codemode.enabled = enabled;
                            codemode.mode = mode;
                            codemode.store = store;
                            persist(
                                ConfigEdit::Codemode {
                                    enabled,
                                    mode,
                                    store,
                                },
                                &ctx.connections,
                                config_path.as_deref(),
                                connections_path.as_deref(),
                                &ctx.event_tx,
                            )
                            .await;
                        }
                    }
                    Command::SaveConfig => {
                        persist(
                            ConfigEdit::Unchanged,
                            &ctx.connections,
                            config_path.as_deref(),
                            connections_path.as_deref(),
                            &ctx.event_tx,
                        )
                        .await;
                    }
                    Command::LoadSettings => {
                        match build_settings_snapshot(
                            &ctx.config,
                            &ctx.workspace_root,
                            &ctx.trust,
                            config_path.as_deref(),
                        ) {
                            Ok(snapshot) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SettingsLoaded {
                                        snapshot: Box::new(snapshot),
                                    })
                                    .await;
                            }
                            Err(error) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::ConfigError {
                                        error: error.to_string(),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::ApplySettings { scope, edits } => {
                        let saved = apply_settings_edits(
                            config_path.as_deref(),
                            &ctx.workspace_root,
                            &ctx.trust,
                            scope,
                            &edits,
                        );
                        let outcome = saved.and_then(|()| {
                            let config = load_core_config(
                                &ctx.workspace_root,
                                &ctx.trust,
                                config_path.as_deref(),
                            )?;
                            apply_core_config(&mut ctx, config);
                            build_settings_snapshot(
                                &ctx.config,
                                &ctx.workspace_root,
                                &ctx.trust,
                                config_path.as_deref(),
                            )
                        });
                        match outcome {
                            Ok(snapshot) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SettingsLoaded {
                                        snapshot: Box::new(snapshot),
                                    })
                                    .await;
                            }
                            Err(error) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::ConfigError {
                                        error: error.to_string(),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::ReloadConfig => {
                        if let Ok(config) = load_core_config(
                            &ctx.workspace_root,
                            &ctx.trust,
                            config_path.as_deref(),
                        ) {
                            apply_core_config(&mut ctx, config);
                        }
                    }
                    Command::NewSession => {
                        if stream_busy(&ctx.active_stream, &ctx.event_tx).await {
                            continue;
                        }
                        overflow_retries = 0;
                        pending_retry = None;
                        turn_retries = 0;
                        ctx.context_announced = false;
                        release_active_lock(&mut ctx).await;
                        clear_steered(&mut steered, &ctx.steer, &ctx.event_tx).await;
                        dismiss_pending_questions(&mut pending_questions);
                        dismiss_pending_permissions(&mut pending_permissions);
                        dismiss_pending_passphrases(&mut pending_passphrases);
                        ctx.session = Some(Arc::new(Mutex::new(Session::new())));
                        let _ = ctx.event_tx.send(Event::SessionStarted).await;
                    }
                    Command::SendMessage {
                        content,
                        attachments,
                        model,
                    } => {
                        let attachments = match
                            crate::attachments::resolve_attachments(
                                &ctx.workspace_root,
                                attachments,
                                crate::attachments::AttachmentSettings::from(
                                    &ctx.config.attachments,
                                ),
                            )
                            .await
                        {
                            Ok(prepared) => prepared,
                            Err(error) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::StreamError { error })
                                    .await;
                                continue;
                            }
                        };
                        if is_busy(&ctx, pending_retry.as_ref()) {
                            steered.push((content.clone(), attachments, model));
                            ctx.steer.arm();
                            let _ = ctx.event_tx.send(Event::PromptSteered { content }).await;
                            continue;
                        }
                        overflow_retries = 0;
                        pending_retry = None;
                        turn_retries = 0;
                        ctx.active_stream = None;
                        ctx.start_user_turn(content, attachments, false, model).await;
                    }
                    Command::SideQuestion { id, question } => {
                        ctx.start_side_question(id, question).await;
                    }
                    Command::CancelSideQuestion { id } => {
                        stop_side_question(
                            &mut ctx,
                            id,
                            &mut pending_permissions,
                            &mut pending_passphrases,
                        )
                        .await;
                    }
                    Command::RunBash { command } => {
                        let id = next_bash_id;
                        next_bash_id += 1;
                        let _ = ctx
                            .event_tx
                            .send(Event::BashStarted {
                                id,
                                command: command.clone(),
                            })
                            .await;
                        let shell = ctx.shell.clone();
                        let event_tx = ctx.event_tx.clone();
                        let cwd = ctx.workspace_root.clone();
                        let passphrase_gate = (!ctx.headless)
                            .then(|| PassphraseGate::new(ctx.passphrase_tx.clone()));
                        tokio::spawn(async move {
                            let started = std::time::Instant::now();
                            let (chunk_tx, mut chunk_rx) =
                                tokio::sync::mpsc::channel::<crate::tools::ShellChunk>(64);
                            let pump = tokio::spawn({
                                let event_tx = event_tx.clone();
                                async move {
                                    while let Some(chunk) = chunk_rx.recv().await {
                                        let _ = event_tx
                                            .send(Event::BashOutput {
                                                id,
                                                stdout: chunk.stdout,
                                                stderr: chunk.stderr,
                                            })
                                            .await;
                                    }
                                }
                            });
                            let result = crate::tools::run_shell_command(
                                &shell,
                                &command,
                                &cwd,
                                None,
                                &crate::tools::ShellOutputTx::full(chunk_tx),
                                None,
                                passphrase_gate.as_ref(),
                            )
                            .await;
                            let _ = pump.await;
                            let duration_ms = started.elapsed().as_millis() as u64;
                            let finished = match result {
                                Ok(run) => Event::BashFinished {
                                    id,
                                    ok: run.status.success(),
                                    exit: run.status.code(),
                                    stdout: run.out,
                                    stderr: run.err,
                                    duration_ms,
                                },
                                Err(error) => Event::BashFinished {
                                    id,
                                    ok: false,
                                    exit: None,
                                    stdout: error,
                                    stderr: String::new(),
                                    duration_ms,
                                },
                            };
                            let _ = event_tx.send(finished).await;
                        });
                    }
                    Command::CancelStream => {
                        let live = ctx
                            .active_stream
                            .as_ref()
                            .is_some_and(|handle| !handle.is_finished());
                        if live && let Some(flow) = ctx.flow.clone() {
                            // Ask the run to stop at its next boundary; it
                            // persists its own partial and reports
                            // `StreamOutcome::Cancelled`. Dismissing the asks
                            // lets a tool blocked on one return to a boundary.
                            dismiss_pending_questions(&mut pending_questions);
                            dismiss_pending_permissions(&mut pending_permissions);
                            dismiss_pending_passphrases(&mut pending_passphrases);
                            flow.cancel();
                            cancel_deadline =
                                Some(tokio::time::Instant::now() + CANCEL_GRACE);
                            continue;
                        }
                        let mut aborted = cut_running_stream(
                            &mut ctx,
                            &mut pending_questions,
                            &mut pending_permissions,
                            &mut pending_passphrases,
                        )
                        .await;
                        if !aborted
                            && let Some(pending) = pending_retry.take()
                        {
                            turn_retries = 0;
                            let _ = ctx.event_tx.send(Event::StreamError { error: pending.message }).await;
                            aborted = true;
                        }
                        // The current agent-loop window ended; the next
                        // steered prompt takes over immediately.
                        if aborted {
                            ctx.steer.reset();
                            if !steered.is_empty() {
                                let (content, attachments, model) = steered.remove(0);
                                ctx.active_stream = None;
                                ctx
                                    .start_user_turn(content, attachments, true, model)
                                    .await;
                            }
                        }
                    }
                    Command::ListSessions => match ctx.store.list_sessions().await {
                        Ok(sessions) => {
                            let _ = ctx.event_tx.send(Event::SessionsLoaded { sessions }).await;
                        }
                        Err(e) => {
                            let _ = ctx.event_tx
                                .send(Event::SessionError {
                                    error: e.to_string(),
                                })
                                .await;
                        }
                    },
                    Command::LoadAttachmentMedia { hashes } => {
                        let mut items = Vec::with_capacity(hashes.len());
                        for hash in hashes {
                            let bytes = ctx.store.attachment_blob(&hash).await.ok().flatten();
                            items.push(crate::event::LoadedAttachment {
                                sha256: hash,
                                bytes,
                            });
                        }
                        ctx.event_tx
                            .send(Event::AttachmentMedia { items })
                            .await
                            .ok();
                    }
                    Command::ProbeAttachments { token, paths } => {
                        let items = paths
                            .iter()
                            .map(|path| {
                                crate::attachments::probe_attachment(
                                    &ctx.workspace_root,
                                    path,
                                )
                            })
                            .collect();
                        ctx.event_tx
                            .send(Event::AttachmentsProbed { token, items })
                            .await
                            .ok();
                    }
                    Command::SearchAttachments { token, dir, query } => {
                        let base = crate::attachments::resolve_dir(
                            &ctx.workspace_root,
                            dir.as_deref(),
                        );
                        // One list per searched directory: reuse it while the
                        // finder stays put, rebuild when it moves (or on the
                        // first request).
                        let reusable = attach_index
                            .as_ref()
                            .is_some_and(|index| index.base() == base);
                        if !reusable {
                            attach_index = None;
                            let root = base.clone();
                            let built = tokio::task::spawn_blocking(move || {
                                crate::attachments::AttachmentIndex::build(&root)
                            })
                            .await
                            .expect("the indexer cannot join-fail");
                            match built {
                                Ok(index) => attach_index = Some(index),
                                Err(error) => {
                                    ctx.event_tx
                                        .send(Event::AttachmentCandidates {
                                            token,
                                            items: Vec::new(),
                                            error: Some(error),
                                        })
                                        .await
                                        .ok();
                                    continue;
                                }
                            }
                        }
                        let items = attach_index.as_ref().map_or_else(Vec::new, |index| {
                            index.candidates(
                                &query,
                                &ctx.workspace_root,
                                crate::attachments::MAX_CANDIDATES,
                            )
                        });
                        ctx.event_tx
                            .send(Event::AttachmentCandidates {
                                token,
                                items,
                                error: None,
                            })
                            .await
                            .ok();
                    }
                    Command::ListDirectories { token, path } => {
                        let items =
                            crate::attachments::directory_candidates(&ctx.workspace_root, &path);
                        ctx.event_tx
                            .send(Event::DirectoryCandidates { token, items })
                            .await
                            .ok();
                    }
                    Command::AttachClipboard => {
                        let settings = crate::attachments::AttachmentSettings::from(
                            &ctx.config.attachments,
                        );
                        let result = tokio::task::spawn_blocking(move || {
                            crate::clipboard::fetch_image(&settings)
                        })
                        .await
                        .expect("the clipboard reader cannot join-fail");
                        match result {
                            Ok(attachment) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::ClipboardImage { attachment })
                                    .await;
                            }
                            Err(error) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::AttachmentNotice { text: error })
                                    .await;
                            }
                        }
                    }
                    Command::LoadSession { id } => {
                        if stream_busy(&ctx.active_stream, &ctx.event_tx).await {
                            continue;
                        }
                        pending_retry = None;
                        turn_retries = 0;
                        match ctx.store.acquire_session_lock(id, now_ms()).await {
                            Ok(LockAcquire::Held) => {
                                let _ = ctx.event_tx.send(Event::SessionLocked { id }).await;
                                continue;
                            }
                            Ok(_) => {
                                if ctx.locked_session != Some(id) {
                                    release_active_lock(&mut ctx).await;
                                    ctx.locked_session = Some(id);
                                }
                            }
                            Err(_) => {}
                        }
                        clear_steered(&mut steered, &ctx.steer, &ctx.event_tx).await;
                        dismiss_pending_questions(&mut pending_questions);
                        dismiss_pending_permissions(&mut pending_permissions);
                        dismiss_pending_passphrases(&mut pending_passphrases);
                        match ctx.store.load_session(id).await {
                            Ok(stored) => {
                                let loaded = Session::from_stored(stored);
                                ctx.session = Some(Arc::new(Mutex::new(loaded.clone())));
                                ctx.context_announced = false;
                                let _ = ctx.event_tx
                                    .send(Event::SessionLoaded {
                                        id,
                                        title: loaded.title.clone().unwrap_or_default(),
                                        session: loaded,
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx.event_tx
                                    .send(Event::SessionError {
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::SaveScroll { id, scroll } => {
                        // Fire-and-forget: a failed scroll write is harmless
                        // and must never surface as a session error.
                        let _ = ctx.store.set_scroll(id, scroll).await;
                    }
                    Command::SetTitle { title } => {
                        let title = title.trim();
                        if title.is_empty() {
                            continue;
                        }
                        let Some(s) = &ctx.session else { continue; };
                        let mut guard = s.lock().await;
                        let Some(id) = guard.id else { continue; };
                        if guard.title.as_deref() == Some(title) {
                            continue;
                        }
                        match ctx.store.set_title(id, title).await {
                            Ok(()) => {
                                guard.title = Some(title.to_string());
                                drop(guard);
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionTitleChanged {
                                        id,
                                        title: title.to_string(),
                                    })
                                    .await;
                            }
                            Err(e) => {
                                drop(guard);
                                let _ = ctx.event_tx
                                    .send(Event::SessionError {
                                        error: format!("failed to set title: {e}"),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::GenTitle => {
                        let Some(s) = &ctx.session else {
                            let _ = ctx
                                .event_tx
                                .send(Event::SessionError {
                                    error: "no active session".to_string(),
                                })
                                .await;
                            continue;
                        };
                        let request = {
                            let guard = s.lock().await;
                            match (guard.id, guard.title.clone(), guard.first_user_prompt()) {
                                (Some(id), Some(title), Some(prompt)) => {
                                    Some((id, title, prompt.to_string()))
                                }
                                _ => None,
                            }
                        };
                        let Some((id, current, prompt)) = request else {
                            let _ = ctx
                                .event_tx
                                .send(Event::SessionError {
                                    error: "no user prompt yet".to_string(),
                                })
                                .await;
                            continue;
                        };
                        let title_cfg = ctx.config.ui.title.clone();
                        if let Err(error) = spawn_title_draft(
                            &mut ctx.clients,
                            &mut ctx.connections,
                            &ctx.event_tx,
                            &mut ctx.store,
                            s.clone(),
                            id,
                            &title_cfg,
                            // Compare-and-swap from the current title: a
                            // manual rename that lands while the call runs
                            // wins, and a concurrently finishing automatic
                            // draft (which swaps from the provisional
                            // title) cannot clobber the result.
                            current,
                            prompt,
                        ) {
                            // The manual trigger reports resolve/connection
                            // failures too; the status bar shows them.
                            let _ = ctx
                                .event_tx
                                .send(Event::TitleError { error })
                                .await;
                        }
                    }
                    Command::DeleteSession { id } => {
                        if stream_busy(&ctx.active_stream, &ctx.event_tx).await {
                            continue;
                        }
                        if let Ok(true) = ctx.store.locked_by_other(id, now_ms()).await {
                            let _ = ctx.event_tx.send(Event::SessionLocked { id }).await;
                            continue;
                        }
                        pending_retry = None;
                        turn_retries = 0;
                        clear_steered(&mut steered, &ctx.steer, &ctx.event_tx).await;
                        match ctx.store.delete_session(id).await {
                            Ok(()) => {
                                if ctx.locked_session == Some(id) {
                                    ctx.locked_session = None;
                                }
                                if let Some(s) = &ctx.session
                                    && s.lock().await.id == Some(id)
                                {
                                    *s.lock().await = Session::new();
                                    ctx.context_announced = false;
                                }
                                let _ = ctx.event_tx.send(Event::SessionDeleted { id }).await;
                            }
                            Err(e) => {
                                let _ = ctx.event_tx
                                    .send(Event::SessionError {
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::SearchHistory { query } => {
                        let query = query.trim().to_string();
                        if query.is_empty() {
                            let _ = ctx.event_tx.send(Event::SearchResults { hits: vec![] }).await;
                            continue;
                        }
                        let mut fts_hits = match ctx.store.search_messages(&query, SEARCH_LIMIT).await {
                            Ok(hits) => hits,
                            Err(e) => {
                                let _ = ctx.event_tx
                                    .send(Event::SearchError {
                                        error: e.to_string(),
                                    })
                                    .await;
                                continue;
                            }
                        };
                        if let Some(setup) = &ctx.embedding_setup {
                            if let Some(handle) = semantic_search.take() {
                                handle.abort();
                            }
                            let store_sem = ctx.store.clone();
                            let setup_sem = setup.clone();
                            let tx_sem = ctx.event_tx.clone();
                            let fts_sem = std::mem::take(&mut fts_hits);
                            let query_sem = query.clone();
                            semantic_search = Some(
                                tokio::spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                                    let texts = vec![query_sem];
                                    let vecs = setup_sem
                                        .client
                                        .embed(&setup_sem.model, setup_sem.dims, &texts)
                                        .await;
                                    let Ok(mut vecs) = vecs else { return };
                                    let Some(vec) = vecs.pop() else { return };
                                    let Ok(semantic_hits) =
                                        store_sem.clone().semantic_search(vec, SEARCH_LIMIT).await
                                    else {
                                        return;
                                    };
                                    let merged = embeddings::rrf_merge(
                                        fts_sem,
                                        semantic_hits,
                                        60,
                                        SEARCH_LIMIT as usize,
                                    );
                                    let _ = tx_sem.send(Event::SearchResults { hits: merged }).await;
                                })
                                .abort_handle(),
                            );
                        }
                        let _ = ctx.event_tx.send(Event::SearchResults { hits: fts_hits }).await;
                    }
                    Command::AnswerQuestion { id, answers } => {
                        if let Some(respond) = pending_questions.remove(&id) {
                            let _ = respond.send(answers);
                        }
                    }
                    Command::PermissionDecide { id, decision } => {
                        if let Some((_, respond)) = pending_permissions.remove(&id) {
                            let _ = respond.send(decision);
                        }
                    }
                    Command::PassphraseAnswer { id, passphrase } => {
                        if let Some((_, respond)) = pending_passphrases.remove(&id) {
                            let _ = respond.send(passphrase);
                        }
                    }
                    Command::ForkSession { node, summarize, after } => {
                        // A fork rewinds the active path, so a running turn is
                        // cut first (persisted interrupted) and the queued
                        // steered prompts belong to a discarded context: wipe
                        // the queue and let the TUI drop its display.
                        if cut_running_stream(
                            &mut ctx,
                            &mut pending_questions,
                            &mut pending_permissions,
                            &mut pending_passphrases,
                        )
                        .await
                        {
                            ctx.steer.reset();
                        }
                        clear_steered(&mut steered, &ctx.steer, &ctx.event_tx).await;
                        pending_retry = None;
                        turn_retries = 0;
                        let Some(s) = &ctx.session else { continue; };
                        let Some(sid) = s.lock().await.id else { continue; };
                        let summarizer = if summarize {
                            match summarizer_for(&mut ctx).await {
                                Some(pair) => Some(pair),
                                None => continue,
                            }
                        } else {
                            None
                        };
                        let limits = active_compaction_settings(&ctx);
                        match fork_session(
                            &mut ctx.store,
                            sid,
                            node,
                            summarize,
                            after,
                            summarizer.as_ref(),
                            limits,
                            &ctx.event_tx,
                        )
                        .await
                        {
                            Ok(prompt) => {
                                if let Err(e) = reload_and_emit(&mut ctx, sid, prompt).await {
                                    let _ = ctx
                                        .event_tx
                                        .send(Event::SessionError { error: e })
                                        .await;
                                }
                            }
                            Err(e) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError {
                                        error: format!("fork failed: {e}"),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::DeleteBranch { node } => {
                        if stream_busy(&ctx.active_stream, &ctx.event_tx).await {
                            continue;
                        }
                        pending_retry = None;
                        turn_retries = 0;
                        let Some(s) = &ctx.session else { continue; };
                        let Some(sid) = s.lock().await.id else { continue; };
                        let rewound = match delete_branch(&mut ctx.store, sid, node).await {
                            // `None`: the node was already gone (a stale popup),
                            // so the refresh below just catches the tree up.
                            Ok(rewound) => rewound == Some(true),
                            Err(e) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError {
                                        error: format!("branch delete failed: {e}"),
                                    })
                                    .await;
                                continue;
                            }
                        };
                        match ctx.store.load_session(sid).await {
                            Ok(stored) => {
                                let session = Session::from_stored(stored);
                                if rewound {
                                    // The active path lost its tail with the
                                    // deleted subtree: the live session walks
                                    // back to the surviving parent, and the
                                    // queued steered prompts belonged to the
                                    // discarded context.
                                    if let Some(s) = &ctx.session {
                                        *s.lock().await = session.clone();
                                    }
                                    clear_steered(&mut steered, &ctx.steer, &ctx.event_tx).await;
                                    let _ = ctx
                                        .event_tx
                                        .send(Event::Forked {
                                            session: session.clone(),
                                            prompt: None,
                                        })
                                        .await;
                                }
                                let _ = ctx.event_tx.send(Event::SessionTree { session }).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError {
                                        error: e.to_string(),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::OpenTree => {
                        let Some(s) = &ctx.session else { continue; };
                        let Some(sid) = s.lock().await.id else { continue; };
                        match ctx.store.load_session(sid).await {
                            Ok(stored) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionTree {
                                        session: Session::from_stored(stored),
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError { error: e.to_string() })
                                    .await;
                            }
                        }
                    }
                    Command::ExportSession { path } => {
                        let Some(s) = &ctx.session else { continue; };
                        let Some(sid) = s.lock().await.id else { continue; };
                        match export_session(&mut ctx.store, sid, path.as_deref()).await {
                            Ok(path) => {
                                let _ = ctx.event_tx.send(Event::SessionExported { path }).await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError { error: e.to_string() })
                                    .await;
                            }
                        }
                    }
                    Command::SwitchScene { name } => {
                        if let Some(error) = switch_scene(&mut ctx, pending_retry.as_ref(), name)
                            .await
                        {
                            let _ = ctx.event_tx.send(Event::SceneError { error }).await;
                        }
                    }
                    Command::CompactSession { instruction } => {
                        // Compaction mutates the active path while the stream
                        // consumer reads it; refuse rather than race a turn.
                        if is_busy(&ctx, pending_retry.as_ref()) {
                            let _ = ctx
                                .event_tx
                                .send(Event::SessionError {
                                    error: "a turn is in flight; wait for it to finish before \
                                           compacting"
                                        .into(),
                                })
                                .await;
                            continue;
                        }
                        let Some(s) = &ctx.session else { continue };
                        let Some(sid) = s.lock().await.id else { continue };
                        let Some((client, model)) = summarizer_for(&mut ctx).await else {
                            continue;
                        };
                        let _ = ctx.event_tx.send(Event::CompactionStarted).await;
                        let limits = active_compaction_settings(&ctx);
                        let compacted = compact_active_path(
                            &mut ctx.store,
                            sid,
                            &client,
                            &model,
                            limits,
                            instruction.as_deref(),
                            None,
                        )
                        .await;
                        let _ = ctx.event_tx.send(Event::CompactionFinished).await;
                        match compacted {
                            Ok(true) => match reload_session(&mut ctx, sid).await {
                                Ok(session) => {
                                    let _ = ctx
                                        .event_tx
                                        .send(Event::SessionCompacted { session })
                                        .await;
                                }
                                Err(e) => {
                                    let _ =
                                        ctx.event_tx.send(Event::SessionError { error: e }).await;
                                }
                            },
                            Ok(false) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError {
                                        error:
                                            "nothing to compact — everything before the kept \
                                             recent messages is already summarized"
                                                .into(),
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError {
                                        error: format!("compaction failed: {e}"),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::RestoreCompaction => {
                        if is_busy(&ctx, pending_retry.as_ref()) {
                            let _ = ctx
                                .event_tx
                                .send(Event::SessionError {
                                    error: "a turn is in flight; wait for it to finish before \
                                           undoing a compaction"
                                        .into(),
                                })
                                .await;
                            continue;
                        }
                        let Some(s) = &ctx.session else { continue };
                        let Some(sid) = s.lock().await.id else { continue };
                        match restore_compaction(&mut ctx.store, sid).await {
                            Ok(true) => match reload_session(&mut ctx, sid).await {
                                Ok(session) => {
                                    let _ = ctx.event_tx.send(Event::SessionCompacted { session }).await;
                                }
                                Err(e) => {
                                    let _ = ctx
                                        .event_tx
                                        .send(Event::SessionError { error: e })
                                        .await;
                                }
                            },
                            Ok(false) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError {
                                        error: "nothing to undo — this session has not been \
                                               compacted"
                                            .into(),
                                    })
                                    .await;
                            }
                            Err(e) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError {
                                        error: format!("undoing the compaction failed: {e}"),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::Replay => {
                        if stream_busy(&ctx.active_stream, &ctx.event_tx).await {
                            continue;
                        }
                        pending_retry = None;
                        turn_retries = 0;
                        ctx.steer.reset();
                        let Some(s) = &ctx.session else { continue; };
                        let session_id = s.lock().await.id;
                        let Some(sid) = session_id else { continue; };
                        let last_user = s.lock().await.last_user_node()
                            .map(|n| (n.content.clone(), n.attachments.clone()));
                        let replay_limits = active_compaction_settings(&ctx);
                        match fork_session(
                            &mut ctx.store,
                            sid,
                            None,
                            false,
                            false,
                            None,
                            replay_limits,
                            &ctx.event_tx,
                        )
                            .await
                        {
                            Ok(_) => {
                                if let Err(e) =
                                    reload_and_emit(&mut ctx, sid, None).await
                                {
                                    let _ = ctx
                                        .event_tx
                                        .send(Event::SessionError { error: e })
                                        .await;
                                    continue;
                                }
                                if let Some((content, attachment_metas)) = last_user {
                                    // Replay re-sends the last stored user
                                    // turn, attachments included: their
                                    // persisted content (or metadata-only
                                    // for pruned blobs) rides along.
                                    let attachments =
                                        crate::attachments::resolve_stored_prepared(
                                            &mut ctx.store,
                                            attachment_metas,
                                        )
                                        .await;
                                    // A replayed turn is a fresh turn: its
                                    // clock starts here.
                                    ctx.turn_started = Some(std::time::Instant::now());
                                    ctx
                                        .self_replay_send(
                                            ChatMsg::user(content),
                                            attachments,
                                            true,
                                            None,
                                            None,
                                            None,
                                        )
                                        .await;
                                }
                            }
                            Err(e) => {
                                let _ = ctx
                                    .event_tx
                                    .send(Event::SessionError {
                                        error: format!("replay failed: {e}"),
                                    })
                                    .await;
                            }
                        }
                    }
                    Command::Reload => {
                        ctx.skills = crate::skills::Skills::load(
                            &ctx.workspace_root,
                            &ctx.config.skills,
                            &ctx.trust,
                        )
                        .with_builtins(ctx.config.codemode.is_possible());
                        let _ = ctx
                            .event_tx
                            .send(Event::SkillsLoaded {
                                skills: ctx.skills.skills.clone(),
                                warnings: ctx.skills.warnings.clone(),
                            })
                            .await;
                        let custom_commands =
                            crate::custom_commands::CustomCommands::load(&ctx.workspace_root);
                        let _ = ctx
                            .event_tx
                            .send(Event::CustomCommandsLoaded {
                                commands: custom_commands.commands.clone(),
                                warnings: custom_commands.warnings.clone(),
                            })
                            .await;
                    }
                    Command::RecallSteered { stacked } => {
                        let content = steered.pop().map(|(content, _, _)| content);
                        if steered.is_empty() {
                            ctx.steer.disarm();
                        }
                        let _ = ctx
                            .event_tx
                            .send(Event::SteeredRecalled { stacked, content })
                            .await;
                    }
                    Command::LspStart { name } => {
                        let mut mgr = ctx.lsp.lock().await;
                        match mgr.start(&name).await {
                            Ok(()) => {
                                emit_lsp_status(&mgr, &ctx.event_tx).await;
                            }
                            Err(e) => {
                                let _ = ctx.event_tx.send(Event::LspError { error: e }).await;
                            }
                        }
                    }
                    Command::LspStop { name } => {
                        let mut mgr = ctx.lsp.lock().await;
                        if let Err(e) = mgr.stop(&name).await {
                            let _ = ctx.event_tx.send(Event::LspError { error: e }).await;
                        }
                        emit_lsp_status(&mgr, &ctx.event_tx).await;
                    }
                    Command::LspRestart { name } => {
                        let mut mgr = ctx.lsp.lock().await;
                        match mgr.restart(&name).await {
                            Ok(()) => {
                                emit_lsp_status(&mgr, &ctx.event_tx).await;
                            }
                            Err(e) => {
                                let _ = ctx.event_tx.send(Event::LspError { error: e }).await;
                            }
                        }
                    }
                    Command::LspList { all, filter } => {
                        let mgr = ctx.lsp.lock().await;
                        let entries = mgr.list(all, filter.as_deref());
                        let mut text = String::new();
                        if entries.is_empty() {
                            text.push_str("no servers matching filter");
                        } else {
                            for e in entries {
                                text.push_str(&format!(
                                    "{:<12} {:<28} {}\n",
                                    e.name,
                                    e.command.join(" "),
                                    e.status.as_str()
                                ));
                            }
                        }
                        let _ = ctx.event_tx
                            .send(Event::LspStatus {
                                servers: mgr.status_snapshot(),
                            })
                            .await;
                        // The list text is surfaced via the side channel of the `lsp` tool itself,
                        // not as a dedicated event; the tool returns it directly.
                        let _ = text;
                    }
                    Command::McpList => {
                        let mgr = ctx.mcp.lock().await;
                        emit_mcp_status(&mgr, &ctx.event_tx).await;
                    }
                    Command::McpReconnect { name } => {
                        let mut mgr = ctx.mcp.lock().await;
                        match mgr.reconnect(&name).await {
                            Ok(()) => emit_mcp_status(&mgr, &ctx.event_tx).await,
                            Err(error) => {
                                // The error notice plus a snapshot in which
                                // the server carries its failure detail.
                                let _ = ctx.event_tx.send(Event::McpError { error }).await;
                                emit_mcp_status(&mgr, &ctx.event_tx).await;
                            }
                        }
                    }
                }
            }
            _ = lsp_pump_tick.tick(), if ctx.lsp.try_lock().map(|m| m.has_active_servers() || m.has_pending_updates()).unwrap_or(false) => {
                let mut mgr = ctx.lsp.lock().await;
                // Pump first (a server's publish lands in the manager's state
                // even if a tool drained the channel while waiting), then take
                // every update no consumer has been told about yet: a tool's
                // wait loop pumps the same channel, so pumping alone must not
                // consume the publish this arm forwards to the TUI.
                mgr.pump_diagnostics().await;
                let updates = mgr.take_updates();
                let had_updates = !updates.is_empty();
                for upd in updates {
                    let _ = ctx.event_tx
                        .send(Event::LspDiagnostics {
                            path: upd.path,
                            diagnostics: upd.diagnostics,
                        })
                        .await;
                }
                // A server whose main loop stopped cannot publish anything
                // else: say why through the session notice and drop it.
                let exited = mgr.take_exited();
                for error in &exited {
                    let _ = ctx
                        .event_tx
                        .send(Event::LspError {
                            error: error.clone(),
                        })
                        .await;
                }
                if had_updates || !exited.is_empty() {
                    emit_lsp_status(&mgr, &ctx.event_tx).await;
                }
            }
            _ = lock_beat.tick() => {
                if let Some(id) = ctx.locked_session {
                    match ctx.store.touch_session_lock(id, now_ms()).await {
                        Ok(true) => {}
                        Ok(false) => {
                            ctx.locked_session = None;
                            let _ = ctx.event_tx.send(Event::SessionLocked { id }).await;
                        }
                        Err(_) => {}
                    }
                }
            }
            question = question_rx.recv() => {
                let Some(req) = question else { break };
                let id = next_question_id;
                next_question_id = next_question_id.wrapping_add(1);
                pending_questions.insert(id, req.respond);
                // A scene may rank the options before they are shown. Ranking
                // is presentation that fails open: anything that stops the
                // decision model leaves the question exactly as the tool asked
                // it. The session's scene name is copied out first, so no lock
                // guard is held across the request.
                let scene_name = match &ctx.session {
                    Some(session) => session.lock().await.scene.clone(),
                    None => None,
                };
                let scene_ranking = scene_name
                    .as_deref()
                    .and_then(|name| ctx.scenes.scene(name))
                    .map(|scene| &scene.ranking);
                let questions = ctx.decisions.rank(req.questions, scene_ranking).await;
                let _ = ctx.event_tx
                    .send(Event::QuestionAsked { id, questions })
                    .await;
            }
            permission = permission_rx.recv() => {
                let Some(req) = permission else { break };
                let id = next_permission_id;
                next_permission_id = next_permission_id.wrapping_add(1);
                let side = req.side;
                pending_permissions.insert(id, (side, req.respond));
                let _ = ctx.event_tx
                    .send(Event::PermissionRequested {
                        id,
                        side,
                        description: req.description,
                        allow_session: req.scope.is_some(),
                        allow_dir: matches!(&req.scope, Some(AskScope::Path(_))),
                    })
                    .await;
            }
            passphrase = passphrase_rx.recv() => {
                let Some(req) = passphrase else { break };
                let id = next_passphrase_id;
                next_passphrase_id = next_passphrase_id.wrapping_add(1);
                let side = req.side;
                pending_passphrases.insert(id, (side, req.respond));
                let _ = ctx.event_tx
                    .send(Event::PassphraseRequested {
                        id,
                        side,
                        prompt: req.prompt,
                        command: req.command,
                        attempt: req.attempt,
                        max_attempts: req.max_attempts,
                    })
                    .await;
            }
            outcome = stream_done_rx.recv() => {
                let Some(outcome) = outcome else { continue };
                // Any terminal outcome ends the run: a pending cancel grace no
                // longer has a target, and the control handle is spent.
                cancel_deadline = None;
                ctx.flow = None;
                match outcome {
                    StreamOutcome::Finished
                    | StreamOutcome::Preempted
                    | StreamOutcome::Cancelled => {
                        overflow_retries = 0;
                        turn_retries = 0;
                        ctx.active_stream = None;
                        // A permission denial cut may leave sibling ask
                        // responders behind; drop them so late decisions are
                        // no-ops (a deny cut fires while tool calls are
                        // running, unlike a steer cut).
                        dismiss_pending_questions(&mut pending_questions);
                        dismiss_pending_permissions(&mut pending_permissions);
                        dismiss_pending_passphrases(&mut pending_passphrases);
                        // Steer in the next queued prompt, if any. The queue
                        // keeps preempting: the fresh turn is armed again so
                        // the next queued prompt cuts in at its next action
                        // boundary instead of waiting for the whole turn.
                        if !steered.is_empty() {
                            let (content, attachments, model) = steered.remove(0);
                            ctx.start_user_turn(content, attachments, true, model).await;
                            if !steered.is_empty() {
                                ctx.steer.arm();
                            }
                        } else {
                            ctx.steer.reset();
                        }
                    }
                    StreamOutcome::Overflowed { compacted } => {
                        if compacted && overflow_retries < MAX_OVERFLOW_RETRIES {
                            overflow_retries += 1;
                            ctx.resume_last_turn(ResumeMode::Overflow).await;
                        } else {
                            overflow_retries = 0;
                            ctx.steer.reset();
                            let _ = ctx.event_tx
                                .send(Event::StreamError {
                                    error: "context budget exceeded and compaction could not keep up; \
                                            start a new message to continue"
                                        .into(),
                                })
                                .await;
                        }
                    }
                    StreamOutcome::RetryableFailure {
                        reason,
                        message,
                        progressed,
                    } => {
                        // The attempt got going before the wire dropped it: what
                        // the retry was for already happened, so the chain is over
                        // and this failure starts a fresh budget rather than
                        // spending the one the attempts before it used.
                        if progressed {
                            turn_retries = 0;
                        }
                        match next_turn_retry(turn_retries, ctx.config.retry.max_retries) {
                            Some((attempt, delay_secs)) => {
                                turn_retries = attempt;
                                let _ = ctx
                                    .event_tx
                                    .send(Event::RetryScheduled {
                                        reason,
                                        message: message.clone(),
                                        attempt,
                                        max_attempts: ctx.config.retry.max_retries,
                                        delay_ms: delay_secs * 1000,
                                    })
                                    .await;
                                pending_retry = Some(PendingRetry {
                                    deadline: tokio::time::Instant::now()
                                        + std::time::Duration::from_secs(delay_secs),
                                    message,
                                });
                            }
                            None => {
                                turn_retries = 0;
                                ctx.steer.reset();
                                let _ = ctx
                                    .event_tx
                                    .send(Event::StreamError { error: message })
                                    .await;
                            }
                        }
                    }
                }
            }
            _ = async {
                if let Some(deadline) = retry_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if retry_deadline.is_some() => {
                pending_retry = None;
                // A retry continues the interrupted reply row in place and the
                // pane keeps its in-flight turn: a turn that finally succeeds
                // commits one reply, as if the cut never happened.
                ctx.resume_last_turn(ResumeMode::TurnRetry).await;
            }
            _ = async {
                if let Some(deadline) = cancel_at {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if cancel_at.is_some() => {
                cancel_deadline = None;
                // The run did not reach a hook boundary within the grace (a
                // wedged tool, a silent provider): fall back to the hard cut.
                // A run that reached its commit already is left alone by
                // `cut_running_stream`'s finishing guard.
                let aborted = cut_running_stream(
                    &mut ctx,
                    &mut pending_questions,
                    &mut pending_permissions,
                    &mut pending_passphrases,
                )
                .await;
                if aborted {
                    ctx.steer.reset();
                    if !steered.is_empty() {
                        let (content, attachments, model) = steered.remove(0);
                        ctx.active_stream = None;
                        ctx.start_user_turn(content, attachments, true, model).await;
                    }
                }
            }
        }
    }

    stop_all_side_questions(&mut ctx).await;
    release_active_lock(&mut ctx).await;

    ctx.lsp.lock().await.shutdown_all().await;
    ctx.mcp.lock().await.shutdown_all();
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

async fn release_active_lock(ctx: &mut CoreCtx) {
    if let Some(id) = ctx.locked_session.take() {
        let _ = ctx.store.release_session_lock(id).await;
    }
}

const SEARCH_LIMIT: u64 = 50;

async fn emit_lsp_status(mgr: &shuvarie_lsp::LspManager, event_tx: &Sender<Event>) {
    let _ = event_tx
        .send(Event::LspStatus {
            servers: mgr.status_snapshot(),
        })
        .await;
}

async fn emit_mcp_status(mgr: &shuvarie_mcp::McpManager, event_tx: &Sender<Event>) {
    let _ = event_tx
        .send(Event::McpStatus {
            servers: mgr.status_snapshot(),
        })
        .await;
}

const AGENT_PREAMBLE: &str = "\
You are Shuvarie, an agentic coding assistant running in a terminal inside the user's project. \
You can read, write, edit, and delete files, list directories, grep for text, run commands, and fetch \
web pages with the `webfetch` tool (URLs must start with http:// or https://). \
For advanced editing — changes spanning multiple files, renames/moves, or adding files — prefer \
the `apply_patch` tool: it applies one `*** Begin Patch` … `*** End Patch` envelope touching \
several files in a single call. Delete individual files with the `delete_file` tool. \
Prefer using tools to inspect the workspace and verify your work (for example, run the test \
suite after editing code) instead of guessing. When a tool reports an error, fix the cause and \
retry rather than stopping. After finishing the work, summarize what you did and any results in \
a short reply. Keep the reply concise.

You can maintain a session todo list with the `todo` tool (ops: add, update, remove, list, \
new, switch, rename, chapters; statuses: pending, in_progress, done). Todos live in chapters, \
one list per phase of work: `new` names the empty starting chapter, or starts a fresh one and \
keeps the old list as a previous chapter, `switch` makes an earlier chapter current again, and \
`chapters` lists them with their counts. When the user's request needs three or more steps, add \
a todo per step, keep exactly one in_progress while you work on it, and mark each done as soon \
as it is finished. Start a new chapter when the work moves on to a new phase instead of \
discarding a finished list. Todos are surfaced to the user in the chat pane and the sidebar, \
so keep the list current.";

/// Appended to the system preamble for a `/btw` side question. The fork shares
/// the main model, permissions, sandbox, and MCP servers; staying read-only is
/// an instruction on top of those controls, not a separate sandbox.
const SIDE_QUESTION_PREAMBLE: &str = "\
This is a side question asked through `/btw` while the main agent may be working. The \
conversation above is a snapshot of the main conversation at the moment the question was \
asked; the main agent continues separately and nothing you say is written back to it or saved. \
You are answering the side question only. You may read files, search the code, and use the \
other read-only context tools to answer. Stay read-only unless the user explicitly asks you to \
make a change: do not edit files, change the workspace or external state, start subagents or \
workflows, or schedule background tasks on your own. Finish with a direct answer to the side \
question.";

/// Appended to the system preamble when the turn offers the `subagent` tool:
/// when delegating is worth it, and what a subagent can and cannot see.
const SUBAGENT_NOTE: &str = "\
You can also delegate work to subagents, exposed as the `subagent` tool: each spawn is a fresh \
agent with its own conversation and the workspace tools (read, edit, search, shell) that carries \
out one self-contained instruction and reports back. A subagent cannot see this conversation, \
does not remember any other subagent run, and cannot spawn subagents. Give it a complete brief — \
what to do, the context and constraints it needs, and what to report — and spawn as many as the \
work needs: several `subagent` calls in one reply run at the same time. Delegate a task when it is \
long, multi-step, or self-contained, and keep quick single tool calls for yourself. You remain \
responsible for the final answer: synthesize the subagents' reports and verify the overall \
outcome.";

/// Appended to the system preamble in headless (`run`) mode, where the
/// `question` tool is dropped from the roster and nobody can answer.
const HEADLESS_NOTE: &str = "\
You are running headlessly, in non-interactive `run` mode: no user is watching and there is no \
`question` tool. When you would otherwise ask which option to take, pick the one you judge best \
and proceed.";

/// Appended to the system preamble when the turn offers the `codemode` tool:
/// which work belongs in a script, and which does not.
const CODEMODE_NOTE: &str = "\
The `codemode` tool runs a Rhai script in which the other tools are callable (`tools::read_file(…)`), \
and its description carries the catalog of what a script can reach, marking the tools that are not \
on your own roster `script only`. Use it for complex, multi-step work — dependent calls chained \
together, one call fanned out over many items, or a large result filtered down before it reaches \
the context — and for every tool marked `script only`. For a straightforward call to a tool in \
your roster, call it directly instead.";

/// The same note when `mode "only"` has left the script tool as the way in:
/// everything the model wants to do is now a call inside a script, so the
/// direct-call escape hatch above would only mislead.
const CODEMODE_ONLY_NOTE: &str = "\
`codemode` is the way in this turn: the tools are reachable only from inside a script, so write one \
script per piece of work instead of a call per step. A tool that still appears on your own roster — \
one a script may not run — is called directly as usual. Your answer is the script's value, so \
report through `text(...)` or its last expression.";

/// Appended to the system preamble when a turn's tool calls may run more than
/// one at a time (the scene's `tool-concurrency` above the sequential `1`): the
/// model must not assume the calls it batches in one message execute one
/// after another.
const CONCURRENCY_NOTE: &str = "\
The tool calls you issue together in one message are not guaranteed to run sequentially: several of \
them may run at the same time and finish in any order. Batch only calls that are independent of one \
another — a call that needs another call's result must wait for that result in a later message.";

/// Appends the per-turn capability notes to the base preamble: the web-search
/// note when the tool is available, the subagent note when the scene offers
/// delegation, the codemode note when the script tool is offered (in its
/// `only` form when a script is the only route to the roster), the concurrency
/// note when a batch may run calls in parallel, and the headless note in
/// `run` mode.
fn preamble_notes(
    base: String,
    web_search: bool,
    subagents: bool,
    headless: bool,
    codemode: Option<crate::tools::codemode::Mode>,
    tool_concurrency: usize,
) -> String {
    let mut base = base;
    if web_search {
        base.push_str(
            "\n\nWeb search is available through the `web_search` tool: use it for current \
             information and documentation beyond your training data, then read a specific \
             result page with `webfetch`.",
        );
    }
    if subagents {
        base.push_str("\n\n");
        base.push_str(SUBAGENT_NOTE);
    }
    match codemode {
        Some(crate::tools::codemode::Mode::Only) => {
            base.push_str("\n\n");
            base.push_str(CODEMODE_ONLY_NOTE);
        }
        Some(_) => {
            base.push_str("\n\n");
            base.push_str(CODEMODE_NOTE);
        }
        None => {}
    }
    if tool_concurrency > 1 {
        base.push_str("\n\n");
        base.push_str(CONCURRENCY_NOTE);
    }
    if headless {
        base.push_str("\n\n");
        base.push_str(HEADLESS_NOTE);
    }
    base
}

#[derive(Debug, Default)]
struct TurnState {
    assistant_message_id: Option<u64>,
    assistant_seq: u64,
    /// The dense index of the reply row this attempt continues (a turn retry),
    /// `None` for a fresh attempt: the resumed attempt fills that row in place
    /// instead of pushing a second partial reply under it.
    continuing_seq: Option<u64>,
    /// Which model (and scene) this turn streams under; persisted with the
    /// assistant row and recorded in the session's per-model usage list.
    attribution: shuvarie_db::Attribution,
    text_segments: Vec<shuvarie_db::TextSegment>,
    pending_reasoning: Vec<shuvarie_db::ReasoningSegment>,
    tool_records: Vec<crate::tool_record::ToolRecord>,
    /// Tool calls started but not yet finished, in start order: when the turn
    /// is cut they persist as killed records so a reload keeps their blocks.
    pending_tools: Vec<PendingToolCall>,
    /// Each subagent spawn's inner chat accumulated so far, keyed by the spawn's
    /// call id: a turn cut mid-spawn persists the partial transcript with the
    /// killed record.
    subagent_transcripts: HashMap<String, Vec<crate::tool_record::SubagentItem>>,
    /// When the turn's wall clock started — the prompt being accepted. Kept
    /// across a retry's resume ([`CoreCtx::resume_last_turn`] re-sends on the
    /// same start) so the committed reply row records the whole turn: failed
    /// attempts, compaction pauses, and tool calls all inside it. `None` when
    /// the caller had no start to hand over (tests).
    started: Option<std::time::Instant>,
    /// Set once this attempt has entered a terminal sequence — the reply
    /// commit, the error/overflow persist, or compaction. The run loop must not
    /// abort the task now: [`cut_running_stream`] leaves it to finish and
    /// report its own outcome, exactly as it already does while a steer cut is
    /// finalizing. Without this, a cancel racing the commit or a compaction
    /// splice tears the row (or detaches the tail from the active path).
    finishing: bool,
}

impl TurnState {
    /// How long the turn has been running, or `None` when its clock is
    /// unknown.
    fn elapsed_ms(&self) -> Option<u64> {
        self.started
            .map(|started| started.elapsed().as_millis() as u64)
    }

    /// The turn's display metadata for its reply row: which model and scene it
    /// ran under, and how long it took.
    fn meta(&self) -> crate::MessageMeta {
        crate::MessageMeta {
            model_code: self.attribution.model_code.clone(),
            scene: self.attribution.scene.clone(),
            duration_ms: self.elapsed_ms(),
        }
    }
}

/// A tool call whose result has not arrived yet: the serialized args plus the
/// moment the call started, so the finished call can record its duration. The
/// name and owning worker also let a streamed shell chunk resolve back to its
/// own call.
struct PendingTool {
    name: String,
    /// The subagent spawn the call belongs to (`None` for the main agent).
    parent: Option<String>,
    args_json: String,
    started: std::time::Instant,
}

/// A started tool call tracked in [`TurnState`] so an interrupted turn can
/// persist the calls that never returned as killed records.
#[derive(Debug, Clone)]
struct PendingToolCall {
    call_id: String,
    name: String,
    args_json: String,
    started: std::time::Instant,
}

/// One subagent spawn in flight: the `subagent` call's serialized args (the
/// instruction) and when it started, so its record carries both.
struct PendingSubagent {
    args_json: String,
    started: std::time::Instant,
}

/// Which rig tool batch a call belongs to (see [`ToolGate`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ToolBatch {
    /// A call of the manager stream's own batch: the host tools and the
    /// `subagent` spawn alike — a spawn is a dynamic tool of that same batch,
    /// so it spends from the same concurrency budget.
    Manager,
    /// A call inside one subagent spawn's own run, keyed by the id of the call
    /// that spawned it (`run_worker_agent` tags every inner call with it).
    Subagent(String),
}

/// A call the model emitted for a batch: what the UI needs to find the block
/// again once the call's turn to run comes.
#[derive(Debug)]
struct QueuedCall {
    call_id: String,
    name: String,
    /// The subagent spawn the call belongs to (`None` for the main agent's own
    /// calls, a `subagent` spawn included).
    parent: Option<String>,
}

#[derive(Default)]
struct BatchQueue {
    /// Started calls whose result has not arrived yet, in start order.
    running: Vec<String>,
    /// Calls emitted for the batch that have not started: they wait for a slot,
    /// in call order — the order rig polls them in.
    queued: std::collections::VecDeque<QueuedCall>,
}

/// Splits a batched tool call into running or waiting.
///
/// rig emits every call of an assistant message's tool batch up front, before
/// any of them executes, and then starts them in call order at most
/// `tool_concurrency` at a time. A call past the free slots has therefore not
/// begun: it waits for an earlier call to settle. Tracking that split lets the
/// UI show a queued call as waiting instead of spinning every block of the
/// batch until its slowest call returns.
struct ToolGate {
    /// Slots per batch: the scene's `tool_concurrency` for the manager stream,
    /// and rig's sequential default inside a worker run (shuvarie never sets a
    /// worker run's concurrency).
    concurrency: usize,
    batches: std::collections::HashMap<ToolBatch, BatchQueue>,
}

impl ToolGate {
    fn new(concurrency: usize) -> Self {
        Self {
            concurrency: concurrency.max(1),
            batches: std::collections::HashMap::new(),
        }
    }

    /// The slots one batch has: the scene's `tool_concurrency` for the manager
    /// stream, and rig's sequential default inside a subagent's own run
    /// (shuvarie never sets a subagent run's concurrency).
    fn slots(&self, batch: &ToolBatch) -> usize {
        match batch {
            ToolBatch::Manager => self.concurrency,
            ToolBatch::Subagent(_) => 1,
        }
    }

    /// Record a call the model emitted for `batch`. `true` when the call takes
    /// one of the batch's slots and runs now; `false` when the batch's earlier
    /// calls hold them all and it queues behind them.
    fn start(&mut self, batch: ToolBatch, call: QueuedCall) -> bool {
        let slots = self.slots(&batch);
        let queue = self.batches.entry(batch).or_default();
        if queue.running.len() < slots {
            queue.running.push(call.call_id);
            true
        } else {
            queue.queued.push_back(call);
            false
        }
    }

    /// Record that the call `call_id` of `batch` settled, freeing its slot: the
    /// call that takes the slot, if one waited for it. rig starts a batch's
    /// calls in call order, so that is the queue's front.
    fn settle(&mut self, batch: ToolBatch, call_id: &str) -> Option<QueuedCall> {
        let slots = self.slots(&batch);
        let queue = self.batches.get_mut(&batch)?;
        match queue.running.iter().position(|running| running == call_id) {
            Some(index) => {
                queue.running.remove(index);
            }
            // A call that never ran — a sibling failed the batch fast, or a hook
            // skipped it — holds no slot: drop it from the queue instead.
            None => queue.queued.retain(|queued| queued.call_id != call_id),
        }
        let promoted = if queue.running.len() < slots {
            queue.queued.pop_front()
        } else {
            None
        };
        if let Some(call) = &promoted {
            queue.running.push(call.call_id.clone());
        }
        // The batch is over once the last of its calls settled: the next batch
        // under this key starts from empty slots.
        if queue.running.is_empty() && queue.queued.is_empty() {
            self.batches.remove(&batch);
        }
        promoted
    }
}

/// Announce that a queued call took a free slot and began executing, so the UI
/// can leave the block's waiting state.
async fn announce_tool_running(event_tx: &Sender<Event>, call: QueuedCall) {
    let _ = event_tx
        .send(Event::ToolRunning {
            name: call.name,
            parent: call.parent,
            call_id: call.call_id,
        })
        .await;
}

/// The clock of a call that waited for a concurrency slot starts when its turn
/// comes, not when the batch announced it: the wait in the queue is not time the
/// call spent running, so the block's live timer (which the UI restarts on
/// [`Event::ToolRunning`]) and the duration this turn records count only the
/// run. Resets whichever record the call left at its announcement — a manager or
/// worker tool call, a worker-tool start, and the turn's kill backup.
async fn restart_promoted_clock(
    call: &QueuedCall,
    pending_tool_args: &mut HashMap<String, PendingTool>,
    pending_subagent_tools: &mut HashMap<String, PendingTool>,
    pending_subagents: &mut HashMap<String, PendingSubagent>,
    turn_state: &Arc<Mutex<TurnState>>,
) {
    let now = std::time::Instant::now();
    for pending in [
        pending_tool_args.get_mut(&call.call_id),
        pending_subagent_tools.get_mut(&call.call_id),
    ]
    .into_iter()
    .flatten()
    {
        pending.started = now;
    }
    if let Some(pending) = pending_subagents.get_mut(&call.call_id) {
        pending.started = now;
    }
    let mut ts = turn_state.lock().await;
    if let Some(pending) = ts
        .pending_tools
        .iter_mut()
        .find(|pending| pending.call_id == call.call_id)
    {
        pending.started = now;
    }
}

/// Spawn the fire-and-forget LLM title draft for session `id`: ask the
/// model configured under `ui.title` `llm` (defaults: the active provider's
/// catalog small model) to title the session from `prompt`, then
/// compare-and-swap the store title from `expected` to the sanitized reply —
/// the write lands only while the title still reads `expected`, so a manual
/// rename that lands meanwhile wins and two racing drafts cannot clobber
/// each other. The in-memory session and a `SessionTitleChanged` event are
/// updated only when the swap took effect. `Err(reason)` when no model
/// resolves or the provider client cannot be built — both callers report it as
/// an [`Event::TitleError`], and a failure inside the spawned call reports the
/// same event.
#[allow(clippy::too_many_arguments)]
fn spawn_title_draft(
    clients: &mut HashMap<String, ProviderClient>,
    connections: &mut Connections,
    event_tx: &Sender<Event>,
    store: &mut Store,
    session: Arc<Mutex<Session>>,
    id: uuid::Uuid,
    cfg: &TitleConfig,
    expected: String,
    prompt: String,
) -> Result<(), String> {
    let Some((name, model)) =
        crate::title::resolve_model(connections, cfg.provider.as_deref(), cfg.model.as_deref())
    else {
        return Err("no model available for title generation".to_string());
    };
    let client = client_for(clients, connections, event_tx, &name)
        .cloned()
        .map_err(|e| format!("title generation failed: {e}"))?;
    let mut store = store.clone();
    let event_tx = event_tx.clone();
    let preamble = cfg.system_prompt.clone();
    tokio::spawn(async move {
        let generated =
            match crate::title::generate(&client, &model, preamble.as_deref(), &prompt).await {
                Ok(Some(generated)) => generated,
                // Nothing usable came back: the provisional title stands.
                Ok(None) => return,
                Err(error) => {
                    let _ = event_tx.send(Event::TitleError { error }).await;
                    return;
                }
            };
        if let Ok(true) = store.set_title_if(id, &expected, &generated).await {
            // Only when the in-memory title is still the expected one: a
            // manual rename that landed after the swap wins instead.
            let mut guard = session.lock().await;
            if guard.title.as_deref() == Some(expected.as_str()) {
                guard.title = Some(generated.clone());
                drop(guard);
                let _ = event_tx
                    .send(Event::SessionTitleChanged {
                        id,
                        title: generated,
                    })
                    .await;
            }
        }
    });
    Ok(())
}

/// The active path's message ids, root → tip: the parent chain from the
/// stored leaf, with [`shuvarie_db::EMPTY_LEAF`] meaning a cleared path (an
/// empty chain) and the newest message as a fallback for legacy unset or
/// dangling leaves. The `seen` guard makes a corrupt parent cycle terminate.
fn chain_of(stored: &shuvarie_db::StoredSession) -> Vec<u64> {
    let by_id: std::collections::HashMap<u64, Option<u64>> = stored
        .messages
        .iter()
        .map(|m| (m.id, m.parent_id))
        .collect();
    let newest = || stored.messages.iter().max_by_key(|m| m.seq).map(|m| m.id);
    let mut leaf = match stored.leaf_id {
        Some(shuvarie_db::EMPTY_LEAF) => None,
        Some(id) => by_id.contains_key(&id).then_some(id).or_else(newest),
        None => newest(),
    };
    let mut ids = Vec::with_capacity(stored.messages.len());
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = leaf {
        if !seen.insert(id) {
            break;
        }
        ids.push(id);
        leaf = by_id.get(&id).copied().flatten();
    }
    ids.reverse();
    ids
}

/// Whether `needle` (usually the active leaf) lies in the subtree rooted at
/// `root_id`.
fn subtree_contains(
    stored: &shuvarie_db::StoredSession,
    root_id: u64,
    needle: Option<u64>,
) -> bool {
    let Some(needle) = needle else {
        return false;
    };
    let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
    for m in &stored.messages {
        if let Some(parent) = m.parent_id {
            children.entry(parent).or_default().push(m.id);
        }
    }
    let mut queue = vec![root_id];
    while let Some(id) = queue.pop() {
        if id == needle {
            return true;
        }
        if let Some(kids) = children.remove(&id) {
            queue.extend(kids);
        }
    }
    false
}

/// Delete the subtree rooted at `node`: the node itself, every descendant,
/// and their tool calls. A node on the active path takes the path's tail with
/// it, so the leaf first rewinds to the node's parent — deleting a root
/// clears the path to an empty conversation. Returns whether the active path
/// moved (the caller then reloads the chat pane), or `None` when the node is
/// not in the tree (nothing to delete).
async fn delete_branch(
    store: &mut Store,
    session_id: uuid::Uuid,
    node: u64,
) -> Result<Option<bool>, String> {
    let stored = store
        .load_session(session_id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(parent) = stored
        .messages
        .iter()
        .find(|m| m.id == node)
        .map(|m| m.parent_id)
    else {
        return Ok(None);
    };
    let rewound = subtree_contains(&stored, node, stored.leaf_id);
    if rewound {
        store
            .set_active_leaf(session_id, parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    store
        .delete_branch(session_id, node)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Some(rewound))
}

/// Fork the session at a node: the active path is re-rooted *before* the
/// node — its parent becomes the fork tip and the node's own content is
/// returned for recall into the input — optionally creating an LLM summary
/// of the prefix before the fork point first. With `after`, the node is
/// walked to instead of being forked away: it becomes the fork tip itself
/// and nothing is recalled (the tree's tool rows walk to their reply and
/// reply rows walk to themselves this way). Summary and system nodes are
/// compaction markers rather than turns, so they walk to themselves without
/// a recall. `node: None` walks to the active path's last user prompt
/// (`/undo`). Returns the recalled content, `None` when there was nothing
/// to fork.
#[allow(clippy::too_many_arguments)]
async fn fork_session(
    store: &mut Store,
    session_id: uuid::Uuid,
    node_id: Option<u64>,
    summarize: bool,
    after: bool,
    summarizer: Option<&(ProviderClient, String)>,
    limits: crate::compaction::CompactionSettings,
    event_tx: &Sender<Event>,
) -> Result<Option<String>, String> {
    let stored = store
        .load_session(session_id)
        .await
        .map_err(|e| e.to_string())?;
    let by_id: HashMap<u64, &shuvarie_db::StoredMessage> =
        stored.messages.iter().map(|m| (m.id, m)).collect();
    let target = match node_id {
        Some(id) => Some(id),
        None => {
            let chain = chain_of(&stored);
            chain
                .iter()
                .rev()
                .filter_map(|id| by_id.get(id).copied())
                .find(|m| m.role == shuvarie_db::MsgRole::User)
                .map(|m| m.id)
        }
    };
    let Some(target) = target else {
        return Ok(None);
    };
    let node = by_id.get(&target).ok_or("unknown node")?;
    let (fork_tip, prompt): (Option<u64>, Option<String>) =
        if after || node.summary || node.role == shuvarie_db::MsgRole::System {
            // Walk-to forks: markers walk to themselves, and `after` forks to
            // the targeted turn node (the tree's tool rows walk to their
            // reply, reply rows to themselves). Nothing is recalled.
            (Some(node.id), None)
        } else {
            let recalled = (!node.content.trim().is_empty()).then(|| node.content.clone());
            (node.parent_id, recalled)
        };

    if summarize {
        let Some(tip) = fork_tip else {
            // Forking before the root prompt: nothing to summarize, the tree
            // simply walks to an empty path.
            store
                .set_active_leaf(session_id, None)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(prompt);
        };
        // The prefix to summarize is the fork tip's own ancestor chain
        // (root → tip), which works for nodes off the current path too.
        let tip_chain: Vec<u64> = {
            let mut ids = Vec::new();
            let mut cur = Some(tip);
            let mut seen = std::collections::HashSet::new();
            while let Some(id) = cur {
                if !seen.insert(id) {
                    break;
                }
                ids.push(id);
                cur = by_id.get(&id).and_then(|m| m.parent_id);
            }
            ids.reverse();
            ids
        };
        let prefix: Vec<shuvarie_db::StoredMessage> = tip_chain
            .iter()
            .filter_map(|id| by_id.get(id).map(|m| (*m).clone()))
            .collect();
        let chain_index: HashMap<u64, usize> = tip_chain
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, i))
            .collect();
        let records = span_tool_records(&stored, &chain_index, 0..prefix.len());
        let head_text = crate::compaction::serialize_head(&prefix, &records, 0);
        let Some((client, model)) = summarizer else {
            return Err("summarization requested without an active provider".into());
        };
        let _ = event_tx.send(Event::CompactionStarted).await;
        let summary = crate::compaction::summarize(
            client,
            model,
            &head_text,
            &crate::compaction::CheckpointContext {
                limits: limits.limits,
                instruction: None,
                previous: None,
                transcript: None,
                notices: None,
            },
        )
        .await;
        let _ = event_tx.send(Event::CompactionFinished).await;
        let summary = summary.map_err(|e| format!("summarization failed: {e}"))?;
        // The summary takes the fork point's place in the chain: it hangs
        // from the fork node's parent. Turn nodes — forked away before
        // themselves or walked to (`after`) — are reparented under it so
        // the branch keeps its shape; markers are left where they hang.
        let marker = !after && (node.summary || node.role == shuvarie_db::MsgRole::System);
        let reparent = (!marker).then_some(target);
        let summary_msg = store
            .append_summary(session_id, node.parent_id, &summary)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(id) = reparent {
            store
                .set_message_parent(id, Some(summary_msg.id))
                .await
                .map_err(|e| e.to_string())?;
        }
    } else {
        store
            .set_active_leaf(session_id, fork_tip)
            .await
            .map_err(|e| e.to_string())?;
    }
    // A fork rewinds the path, so a checkpoint whose cut is no longer on it
    // describes a conversation that is not being sent: drop it and the session
    // sends whatever its new path holds. A fork that keeps the cut keeps the
    // checkpoint, which is what makes forking inside a compacted tail continue
    // from the same view.
    let reloaded = store
        .load_session(session_id)
        .await
        .map_err(|e| e.to_string())?;
    if reloaded.summary_id.is_some()
        && !reloaded
            .summary_cut_id
            .is_some_and(|cut| chain_of(&reloaded).contains(&cut))
    {
        store
            .set_checkpoint(session_id, None, None, None, None)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(prompt)
}

/// Resolve the active provider's client and model for summarizer-style calls
/// (fork-with-summary, `/compact`), reporting a `SessionError` when either is
/// missing. `None` means the caller must skip the command.
async fn summarizer_for(ctx: &mut CoreCtx) -> Option<(ProviderClient, String)> {
    let Some(active) = ctx.connections.active.clone() else {
        let _ = ctx
            .event_tx
            .send(Event::SessionError {
                error: "no active provider to summarize".into(),
            })
            .await;
        return None;
    };
    let Some(model) = active.model.clone() else {
        let _ = ctx
            .event_tx
            .send(Event::SessionError {
                error: "no active model to summarize".into(),
            })
            .await;
        return None;
    };
    match client_for(
        &mut ctx.clients,
        &mut ctx.connections,
        &ctx.event_tx,
        &active.provider,
    ) {
        Ok(c) => Some((c.clone(), model)),
        Err(e) => {
            let _ = ctx.event_tx.send(Event::SessionError { error: e }).await;
            None
        }
    }
}

/// Run one compaction pass over the active path: select the split (keep the
/// recent tail within `keep_recent_tokens`), serialize the head, summarize it
/// (with the optional focus `instruction`), and record the result as a
/// **checkpoint**.
///
/// Nothing in the transcript is rewritten. The summary is appended as a row of
/// its own and the session is pointed at it and at the first message it keeps
/// verbatim; the rows before that stay where they are, so the history remains
/// whole and navigable, and undoing this is a pointer write
/// ([`restore_compaction`]). The active leaf is not moved either: a compaction
/// is a view of the conversation, not a fork of it.
///
/// `events` brackets the summarizer call with
/// `CompactionStarted`/`CompactionFinished` when given. `Ok(false)` when
/// there is no summarizable span.
async fn compact_active_path(
    store: &mut Store,
    session_id: uuid::Uuid,
    client: &ProviderClient,
    model: &str,
    limits: crate::compaction::CompactionSettings,
    instruction: Option<&str>,
    events: Option<&Sender<Event>>,
) -> Result<bool, String> {
    let stored = store
        .load_session(session_id)
        .await
        .map_err(|e| e.to_string())?;
    let chain = chain_of(&stored);
    let by_id: HashMap<u64, &shuvarie_db::StoredMessage> =
        stored.messages.iter().map(|m| (m.id, m)).collect();
    let path: Vec<shuvarie_db::StoredMessage> = chain
        .iter()
        .filter_map(|id| by_id.get(id).map(|m| (*m).clone()))
        .collect();
    let chain_index: HashMap<u64, usize> =
        chain.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    // The whole path's tool activity sizes the tail: the kept tail is what the
    // next request replays, tool calls and results included.
    let path_records = span_tool_records(&stored, &chain_index, 0..chain.len());
    // Where this pass resumes: the first row the session's current checkpoint did
    // not replace. A checkpoint is off the message tree, so this cannot be
    // inferred from the rows — inferring it was how a second compaction lost the
    // first one's distilled memory and re-summarized the whole session.
    let start = resume_start(&stored, &path);
    let Some(plan) = crate::compaction::select_plan(
        &path,
        &path_records,
        limits.limits.keep_recent_tokens,
        start,
    ) else {
        return Ok(false);
    };
    // What this checkpoint stands in for, across every generation: the record
    // appended to it is regenerated from this span, so a merge supersedes the
    // previous record rather than carrying both.
    let covered: Vec<crate::tool_record::ToolRecord> = path_records
        .iter()
        .filter(|record| (record.message_seq as usize) < plan.cut)
        .cloned()
        .collect();
    let head = &path[plan.start..plan.cut];
    let records: Vec<crate::tool_record::ToolRecord> = path_records
        .into_iter()
        .filter(|record| (plan.start..plan.cut).contains(&(record.message_seq as usize)))
        .collect();
    let head_text = crate::compaction::serialize_head(head, &records, plan.start);
    // The spilled copy keeps every word. The checkpoint tells the next model to
    // read an exact quote, error string or file body from that file, so a copy
    // cut to the summarizer's per-message cap would make the pointer lie about
    // the one thing it exists for.
    let full_text = crate::compaction::serialize_head_full(head, &records, plan.start);
    if let Some(event_tx) = events {
        if plan.over_ceiling() {
            // The tail could not be shrunk under the policy's ceiling — the
            // newest message alone is larger than it — so this checkpoint leaves
            // the session over budget and the next turn compacts again. Say so
            // rather than let a checkpoint that honored nothing look clean.
            let _ = event_tx
                .send(Event::CompactionNotice {
                    text: format!(
                        "compaction kept {kept} tokens, above its {ceiling}-token ceiling: the \
                         newest message alone is that large, so the next turn may compact again",
                        kept = plan.kept_tokens,
                        ceiling = plan.ceiling,
                    ),
                })
                .await;
        }
        let _ = event_tx.send(Event::CompactionStarted).await;
    }
    // The displaced text is kept outside the context window and the checkpoint
    // points at it, so a quote, an error message or a file body from before this
    // point can be read rather than guessed at. Best-effort: a region that could
    // not be written leaves the footer without a path.
    let transcript = limits
        .transcripts
        .as_ref()
        .and_then(|root| crate::compaction::write_transcript_in(root, session_id, &full_text));
    // The previous checkpoint's prose, read from the row the session points at
    // rather than from the path: the row is what carries it now.
    let previous = stored
        .summary_id
        .and_then(|id| stored.messages.iter().find(|message| message.id == id))
        .map(|message| crate::compaction::body(&message.content));
    let checkpoint = crate::compaction::CheckpointContext {
        limits: limits.limits,
        instruction,
        previous,
        transcript: transcript.as_deref(),
        notices: events,
    };
    let summary = match crate::compaction::summarize(client, model, &head_text, &checkpoint).await {
        Ok(summary) => summary,
        Err(error) => {
            // A checkpoint that was never written names no region, so the copy
            // written for it would be a file nothing points at.
            if let Some(path) = &transcript {
                crate::compaction::remove_transcript(path);
            }
            return Err(error);
        }
    };
    if let Some(event_tx) = events {
        let _ = event_tx.send(Event::CompactionFinished).await;
    }
    let summary = format!(
        "{summary}{}\n\n{}",
        match crate::compaction::appendix(&covered) {
            Some(appendix) => format!("\n\n{appendix}"),
            None => String::new(),
        },
        crate::compaction::Info {
            replaced_messages: plan.summarized,
            replaced_tokens: shuvarie_llm::estimate_text_tokens(&head_text),
            kept_messages: plan.kept,
            kept_tokens: plan.kept_tokens,
            transcript,
        }
        .render()
    );
    // The checkpoint is a row off the message tree, so nothing hangs from it and
    // the leaf stays at the tip: the transcript is untouched, and the request
    // view puts this in front of the kept tail
    // (`Session::history_for_send_until`).
    let msg = store
        .append_checkpoint(session_id, &summary)
        .await
        .map_err(|e| e.to_string())?;
    // What this checkpoint replaces becomes the session's previous one, so undo
    // can step back a generation instead of only clearing.
    store
        .set_checkpoint(
            session_id,
            Some(msg.id),
            path.get(plan.cut).map(|message| message.id),
            stored.summary_id,
            stored.summary_cut_id,
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// The index a compaction of `path` resumes from: the first row the session's
/// current checkpoint did not replace.
///
/// A projected checkpoint is off the message tree, so its cut is the only record
/// of where it stopped. A session compacted before the projection existed still
/// carries its checkpoint on the path as a `summary` row, so that row is the
/// resume point there. A cut that no longer resolves means the checkpoint is
/// dropped from the view anyway ([`Session::from_stored`]), so resuming at 0
/// matches what the session sends.
fn resume_start(stored: &shuvarie_db::StoredSession, path: &[shuvarie_db::StoredMessage]) -> usize {
    if stored.summary_id.is_some() {
        return stored
            .summary_cut_id
            .and_then(|cut| path.iter().position(|message| message.id == cut))
            .unwrap_or(0);
    }
    path.iter()
        .rposition(|message| message.summary)
        .unwrap_or(0)
}

/// Undo the session's newest compaction: restore the checkpoint it replaced, or
/// drop back to the whole transcript when it was the first one. The undone
/// checkpoint row is deleted. `Ok(false)` when the session has no checkpoint.
async fn restore_compaction(store: &mut Store, session_id: uuid::Uuid) -> Result<bool, String> {
    let stored = store
        .load_session(session_id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(current) = stored.summary_id else {
        return Ok(false);
    };
    store
        .set_checkpoint(
            session_id,
            stored.prev_summary_id,
            stored.prev_cut_id,
            None,
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
    store
        .delete_message(current)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// Reload a session row into memory, swapping the in-memory session for the
/// reloaded path. Returns the loaded snapshot for the caller's event.
async fn reload_session(ctx: &mut CoreCtx, session_id: uuid::Uuid) -> Result<Session, String> {
    let stored = ctx
        .store
        .load_session(session_id)
        .await
        .map_err(|e| e.to_string())?;
    let loaded = Session::from_stored(stored);
    if let Some(s) = &ctx.session {
        *s.lock().await = loaded.clone();
    }
    Ok(loaded)
}

/// Reload a session after a fork and emit [`Event::Forked`], swapping the
/// in-memory session for the reloaded path.
async fn reload_and_emit(
    ctx: &mut CoreCtx,
    session_id: uuid::Uuid,
    prompt: Option<String>,
) -> Result<(), String> {
    let loaded = reload_session(ctx, session_id).await?;
    let _ = ctx
        .event_tx
        .send(Event::Forked {
            session: loaded,
            prompt,
        })
        .await;
    Ok(())
}

impl CoreCtx {
    /// The turn's codemode wiring, or `None` when the feature is off (the
    /// default). The roster itself is not decided here -- `all_tools` has just
    /// built it, and the scriptable part of it is exactly what
    /// [`crate::tools::codemode::install`] takes.
    fn codemode_wiring(
        &self,
        has_configured_tools: bool,
    ) -> Option<crate::tools::codemode::Wiring> {
        self.codemode_wiring_with_store(
            has_configured_tools,
            std::sync::Arc::clone(&self.codemode_store),
        )
    }

    /// [`Self::codemode_wiring`] over an explicit script store: the main turn
    /// shares the session's store, while a side question gets its own fork.
    fn codemode_wiring_with_store(
        &self,
        has_configured_tools: bool,
        store: std::sync::Arc<shuvarie_codemode::Store>,
    ) -> Option<crate::tools::codemode::Wiring> {
        let config = &self.config.codemode;
        // `auto` only offers the tool when this turn has configured sources for
        // it to orchestrate; `on`/`off` ignore the roster.
        if !config.is_enabled(has_configured_tools) {
            return None;
        }
        Some(crate::tools::codemode::Wiring {
            mode: match config.mode {
                shuvarie_config::CodemodeMode::Declared => crate::tools::codemode::Mode::Declared,
                shuvarie_config::CodemodeMode::DeclareBuiltin => {
                    crate::tools::codemode::Mode::DeclareBuiltin
                }
                shuvarie_config::CodemodeMode::Only => crate::tools::codemode::Mode::Only,
            },
            limits: shuvarie_codemode::Limits {
                // `0` is the config's "unset", not a zero budget: a `0 ms`
                // deadline or no calls at all would be a tool that cannot run.
                timeout: (config.timeout_ms > 0)
                    .then(|| std::time::Duration::from_millis(config.timeout_ms)),
                max_operations: (config.max_operations > 0).then_some(config.max_operations),
                max_tool_calls: (config.max_tool_calls > 0).then_some(config.max_tool_calls),
                max_output_chars: self.max_output_chars,
                store: config.store,
            },
            render: shuvarie_codemode::RenderOptions {
                inline_budget: config.inline_budget,
                ..Default::default()
            },
            // The tools a script may not orchestrate. Their scene overrides are
            // read where the script's own calls are gated (`install`), so the
            // model's direct access to them is untouched.
            tool_scene: crate::scenes::ToolScene::build(Some(&config.tools)),
            store,
        })
    }

    async fn side_question_error(&self, id: u64, error: String) {
        let _ = self
            .event_tx
            .send(Event::SideQuestion {
                id,
                event: SideQuestionEvent::Error { error },
            })
            .await;
    }

    /// Start a `/btw` side question: fork the active conversation in memory
    /// and run one detached agentic turn on it. Nothing here touches the main
    /// session's messages, `turn_state`, `active_stream`, or the store; the
    /// side run's events go out as [`Event::SideQuestion`] under `id` for the
    /// TUI's side-question tab. Several forks may run at once.
    async fn start_side_question(&mut self, id: u64, question: String) {
        let _ = self
            .event_tx
            .send(Event::SideQuestion {
                id,
                event: SideQuestionEvent::Started {
                    question: question.clone(),
                },
            })
            .await;
        let Some(active) = self.connections.active.clone() else {
            self.side_question_error(id, "no active provider".into())
                .await;
            return;
        };
        let provider_name = active.provider;
        let Some(model) = active.model else {
            self.side_question_error(id, "no active model".into()).await;
            return;
        };
        let client = match client_for(
            &mut self.clients,
            &mut self.connections,
            &self.event_tx,
            &provider_name,
        ) {
            Ok(client) => client.clone(),
            Err(error) => {
                self.side_question_error(id, error).await;
                return;
            }
        };
        // The fork: a snapshot of the active path, with the in-flight turn's
        // pending prompt included when there is one. The main session keeps
        // running independently.
        let (mut prior, stored_scene, todo_records, seed_usage) = match &self.session {
            Some(s) => {
                let guard = s.lock().await;
                let end = guard.messages.len();
                (
                    guard.history_for_send_until(end),
                    guard.scene.clone(),
                    guard.tool_records.clone(),
                    guard.last_usage,
                )
            }
            None => (Vec::new(), None, Vec::new(), None),
        };
        let scene = crate::scenes::Scene::resolve(&self.scenes, stored_scene.as_deref());
        let agents_md = crate::context::load_agents_md(&self.workspace_root, &self.trust);
        let agents_budget = agents_md.remaining_budget();
        let loaded_context = agents_md.merged(crate::context::load_context_dir(
            &self.workspace_root,
            agents_budget,
            &self.trust,
        ));
        let base = match scene.prelude() {
            Some(prelude) => match self.skills.preamble_section() {
                Some(section) => format!("{prelude}\n\n{section}"),
                None => prelude.to_string(),
            },
            None => match self.skills.preamble_section() {
                Some(section) => format!("{AGENT_PREAMBLE}\n\n{section}"),
                None => AGENT_PREAMBLE.to_string(),
            },
        };
        let base = format!("{base}\n\n{SIDE_QUESTION_PREAMBLE}");
        // A side question never parks on the `question` tool: it is a one-shot
        // answer, and the main turn's prompt stays the only one the user is
        // expected to answer. Everything else keeps the main turn's controls.
        let passphrase_gate =
            (!self.headless).then(|| PassphraseGate::new(self.passphrase_tx.clone()).tagged(id));
        let (shell_tx, shell_rx) = tokio::sync::mpsc::channel::<crate::tools::ShellChunk>(64);
        let (progress_tx, progress_rx) =
            tokio::sync::mpsc::channel::<crate::tools::ToolProgressChunk>(64);
        let progress = crate::tools::ToolProgressTx::new(progress_tx);
        let file_locks = crate::tools::FileLocks::new();
        let tool_scene = scene.tools();
        let mcp_roster = {
            let mut manager = self.mcp.lock().await;
            for name in manager.specs().keys().cloned().collect::<Vec<_>>() {
                let _ = manager.ensure_connected(&name).await;
            }
            manager.roster()
        };
        let providers = crate::catalog::providers();
        let catalog_provider = self
            .connections
            .providers
            .get(&provider_name)
            .and_then(|pc| pc.catalog_id())
            .and_then(|id| crate::catalog::find_provider(&providers, id))
            .cloned();
        let catalog_model = catalog_provider
            .as_ref()
            .and_then(|p| crate::catalog::find_model(p, &model));
        let accepts_tool_images =
            crate::attachments::supports_images(client.provider_type(), catalog_model);
        let has_configured_tools = !self.config.tools.tools.is_empty()
            || mcp_roster.values().any(|roster| !roster.is_empty());
        let codemode = self.codemode_wiring_with_store(
            has_configured_tools,
            std::sync::Arc::new(shuvarie_codemode::Store::new()),
        );
        let web_search_config = self.config.tools.effective_web_search();
        let web_search = web_search_config.as_ref();
        let base = preamble_notes(
            base,
            web_search.is_some(),
            !scene
                .subagents()
                .is_some_and(|subagents| subagents.disabled),
            self.headless,
            codemode.as_ref().map(|wiring| wiring.mode),
            scene.tool_concurrency(),
        );
        let preamble = crate::context::build_preamble(&base, &loaded_context);
        // A separate deny-cut keeps a permission denial in the side run from
        // cutting the main turn (and the main turn's denials from cutting it);
        // the fork's asks carry its id so their prompts land in its tab.
        let side_access = self.access.for_side_question(id);
        let side_cut = side_access.turn_cut().clone();
        side_cut.reset();
        let todo_state = crate::tools::todos::TodoState::from_records(&todo_records);
        let settings = crate::attachments::AttachmentSettings::from(&self.config.attachments);
        let tools = crate::tools::all_tools(
            self.lsp.clone(),
            file_locks.clone(),
            progress.clone(),
            crate::tools::ReadCache::new(),
            self.max_output_chars,
            self.max_output_bytes,
            None,
            passphrase_gate.clone(),
            side_access.clone(),
            crate::tools::ShellOutputTx::new(shell_tx.clone()),
            self.shell.clone(),
            todo_state,
            &tool_scene,
            web_search,
            &settings,
            accepts_tool_images,
            &self.skills,
            &self.config.tools.tools,
            Some(&self.mcp),
            &mcp_roster,
            codemode,
        );
        if let Err(error) = crate::attachments::prepare_for_send(
            &mut prior,
            &[],
            &model,
            accepts_tool_images,
            &settings,
        ) {
            self.side_question_error(id, error).await;
            return;
        }
        let blobs = crate::attachments::collect_blobs(&mut self.store, &prior, &[]).await;
        let prior = crate::scenes::inject_history(&scene, &prior, Some(&question), false);
        let budget = context_budget(&self.config, catalog_provider.as_ref(), &model)
            .map(|b| b.preamble(shuvarie_llm::estimate_text_tokens(&preamble)));
        let crate::agents::SubagentSet { subagent, usage: _ } = crate::agents::build_subagent(
            client.clone(),
            &model,
            self.lsp.clone(),
            file_locks,
            progress,
            self.worker_turns,
            self.max_output_chars,
            self.max_output_bytes,
            budget,
            crate::tools::ShellOutputTx::new(shell_tx),
            self.shell.clone(),
            side_access,
            passphrase_gate,
            &scene,
            web_search,
            &settings,
            accepts_tool_images,
            &self.skills,
        );
        let tool_concurrency = scene.tool_concurrency();
        let prompt = ChatMsg::user(question);
        let turn_spec = shuvarie_llm::TurnSpec {
            max_turns: Some(self.manager_turns),
            ..shuvarie_llm::TurnSpec::new()
        };
        let controlled = client
            .stream_controlled(
                &model,
                Some(&preamble),
                &prompt,
                &prior,
                &blobs,
                tools,
                subagent,
                shuvarie_llm::TurnSettings {
                    spec: turn_spec,
                    context_budget: budget,
                    seed_usage,
                    tool_concurrency,
                },
            )
            .await;
        let flow = controlled.control;
        let stream = merge_turn_channels(controlled.stream, shell_rx, progress_rx);
        let tx = self.event_tx.clone();
        let task = tokio::spawn(async move {
            stream_side_question_to_events(id, stream, tx, tool_concurrency, side_cut).await;
        });
        self.side_runs.insert(id, SideRun { flow, task });
    }

    /// Persist and start streaming a new user turn: an accepted `SendMessage`
    /// or a dispatched steered prompt. Emits [`Event::TurnStarted`] (with the
    /// `steered` flag) before the first stream event so the TUI renders the
    /// user prompt in order. `attachments` are the turn's prepared
    /// attachments (resolved at command time); `model` is the per-turn
    /// streaming override (see [`Command::SendMessage`]); `None` streams on
    /// the active provider.
    async fn start_user_turn(
        &mut self,
        content: String,
        attachments: Vec<crate::attachments::Prepared>,
        steered: bool,
        model: Option<String>,
    ) {
        // A new turn always starts with the preemption signal off: dispatched
        // steered prompts only preempt the stream they were queued during,
        // and a fresh turn must not inherit a stale armed signal.
        self.steer.reset();
        if self.session.is_none() {
            self.session = Some(Arc::new(Mutex::new(Session::new())));
            let _ = self.event_tx.send(Event::SessionStarted).await;
        }
        let s = self.session.clone().unwrap();
        let attachment_items: Vec<(shuvarie_llm::Attachment, Option<Vec<u8>>)> = attachments
            .into_iter()
            .map(|prepared| (prepared.meta, prepared.bytes))
            .collect();
        s.lock().await.push_user_with(
            content.clone(),
            attachment_items
                .iter()
                .map(|(meta, _)| meta.clone())
                .collect(),
        );

        {
            let mut guard = s.lock().await;
            if guard.id.is_none() {
                let title_cfg = self.config.ui.title.clone();
                let title = crate::title::builtin(title_cfg.max_chars);
                let scene = guard.scene.take().or_else(|| self.scenes.default.clone());
                match self
                    .store
                    .create_session(
                        &title,
                        self.connections
                            .active
                            .as_ref()
                            .map(|a| a.provider.as_str()),
                        self.connections
                            .active
                            .as_ref()
                            .and_then(|a| a.model.as_deref()),
                        scene.as_deref(),
                    )
                    .await
                {
                    Ok(id) => {
                        guard.id = Some(id);
                        guard.title = Some(title.clone());
                        guard.scene = scene.clone();
                        // The row starts under this scene, so it is already
                        // announced: the first request injects no interlude
                        // for it.
                        guard.announced_scene = scene.clone();
                        match self.store.acquire_session_lock(id, now_ms()).await {
                            Ok(LockAcquire::Acquired | LockAcquire::Ours) => {
                                self.locked_session = Some(id);
                            }
                            Ok(LockAcquire::Held) | Err(_) => {}
                        }
                        let _ = self
                            .event_tx
                            .send(Event::SessionCreated {
                                id,
                                title: title.clone(),
                                scene,
                            })
                            .await;
                        // Draft the session title in the background when
                        // `ui.title` enables `auto-gen`: the built-in title
                        // stands until the generated title arrives, and the
                        // compare-and-swap write
                        // upgrades it only while no manual rename has
                        // landed meanwhile. Fire-and-forget — a failed or
                        // empty generation keeps the built-in title.
                        if title_cfg.auto_gen
                            && !self.headless
                            && let Err(error) = spawn_title_draft(
                                &mut self.clients,
                                &mut self.connections,
                                &self.event_tx,
                                &mut self.store,
                                s.clone(),
                                id,
                                &title_cfg,
                                title,
                                content.clone(),
                            )
                        {
                            // Surface the failure in the status bar; the turn
                            // itself runs on.
                            let _ = self.event_tx.send(Event::TitleError { error }).await;
                        }
                    }
                    Err(e) => {
                        let _ = self
                            .event_tx
                            .send(Event::StreamError {
                                error: format!("failed to create session: {e}"),
                            })
                            .await;
                        return;
                    }
                }
            }
            let id = guard.id.expect("cannot be poisoned");
            let parent = guard.leaf_id;
            let seq = guard.messages.len() - 1;
            let msg = self
                .store
                .append_message(id, parent, guard.messages.last().unwrap().role, &content)
                .await;
            match msg {
                Ok(msg) => {
                    guard.leaf_id = Some(msg.id);
                    if !attachment_items.is_empty() {
                        // A failed attachment write keeps the turn alive: the
                        // message and its metadata still exist, and the
                        // prepared bytes still ride the in-memory history.
                        if let Err(e) = self
                            .store
                            .attach_message_content(msg.id, id, &attachment_items)
                            .await
                        {
                            let _ = self
                                .event_tx
                                .send(Event::StreamError {
                                    error: format!("failed to persist attachments: {e}"),
                                })
                                .await;
                        }
                    }
                    if let Some(setup) = &self.embedding_setup {
                        let store_idx = self.store.clone();
                        let setup_idx = setup.clone();
                        let content_idx = msg.content.clone();
                        tokio::spawn(async move {
                            let _ = embeddings::index_message(
                                &mut store_idx.clone(),
                                &setup_idx,
                                msg.id,
                                id,
                                seq as u64,
                                &content_idx,
                            )
                            .await;
                        });
                    }
                }
                Err(e) => {
                    let _ = self
                        .event_tx
                        .send(Event::StreamError {
                            error: format!("failed to persist message: {e}"),
                        })
                        .await;
                    return;
                }
            }
        }

        let attachments = s
            .lock()
            .await
            .messages
            .last()
            .map(|message| message.attachments.clone())
            .unwrap_or_default();
        // The turn's clock starts here — the moment the prompt is accepted —
        // so the duration the reply row records covers everything the turn
        // does, compaction pauses and tool calls included.
        self.turn_started = Some(std::time::Instant::now());
        let _ = self
            .event_tx
            .send(Event::TurnStarted {
                content: content.clone(),
                attachments,
                steered,
            })
            .await;
        self.self_replay_send(ChatMsg::user(content), Vec::new(), false, model, None, None)
            .await;
    }

    /// Build a stream for `prompt` and spawn the event-forwarding task. The
    /// prompt is the request's own last message, and its role decides how the
    /// model reads the request: a fresh turn sends a user message, while a
    /// resume sends whichever message its path ended on ([`ResumePlan::of`]) —
    /// a user message carrying tool results, the turn's prompt again, or an
    /// assistant prefill. When `push_user` is set, the content is first
    /// appended as a user message carrying `attachments`' metadata (used by
    /// replay of the last user turn); otherwise the content is re-sent as-is
    /// (used by a steered prompt's dispatch and by resume) and the prompt's
    /// attachments ride the session's newest message. The request's prompt
    /// attachments are the `attachments` set the caller resolved when present —
    /// a replayed turn re-sends its prompt's stored attachments — else the
    /// session's newest message's metadata. A turn resume passes `prior`
    /// explicitly — the request [`Session::last_turn_resume`] built — while a
    /// fresh send leaves it `None` and the active path minus its pending prompt
    /// tip is used. `model_override` is a per-turn `<provider_kind>/<model>`
    /// spec (a custom command's `model` frontmatter); `None` streams on the
    /// active provider. `continuation` is the interrupted reply row a retry
    /// appends to, `None` for a fresh turn (or one that failed before producing
    /// a reply).
    async fn self_replay_send(
        &mut self,
        prompt: ChatMsg,
        attachments: Vec<crate::attachments::Prepared>,
        push_user: bool,
        model_override: Option<String>,
        prior: Option<Vec<ChatMsg>>,
        continuation: Option<Continuation>,
    ) {
        let Some(s) = &self.session else {
            return;
        };
        // Any prior run is over by the time a new request is built: a stale
        // handle must never be the target of a cancel.
        self.flow = None;
        // The prompt's attachment metadata for the request, collected up
        // front since the push below consumes the prepared attachments.
        let prompt_metas: Vec<shuvarie_llm::Attachment> = attachments
            .iter()
            .map(|prepared| prepared.meta.clone())
            .collect();
        if push_user {
            let mut guard = s.lock().await;
            let attachment_items: Vec<(shuvarie_llm::Attachment, Option<Vec<u8>>)> = attachments
                .into_iter()
                .map(|prepared| (prepared.meta, prepared.bytes))
                .collect();
            guard.push_user_with(
                prompt.content.clone(),
                attachment_items
                    .iter()
                    .map(|(meta, _)| meta.clone())
                    .collect(),
            );
            let id = guard.id;
            if let Some(id) = id {
                let parent = guard.leaf_id;
                if let Ok(msg) = self
                    .store
                    .append_message(
                        id,
                        parent,
                        guard.messages.last().expect("cannot be poisoned").role,
                        &prompt.content,
                    )
                    .await
                {
                    guard.leaf_id = Some(msg.id);
                    if !attachment_items.is_empty()
                        && let Err(e) = self
                            .store
                            .attach_message_content(msg.id, id, &attachment_items)
                            .await
                    {
                        let _ = self
                            .event_tx
                            .send(Event::StreamError {
                                error: format!("failed to persist attachments: {e}"),
                            })
                            .await;
                    }
                }
            }
        }
        let (provider_name, model) = match model_override.as_deref() {
            Some(spec) => match resolve_model_override(
                &self.connections,
                &self.config.default_providers,
                spec,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    let _ = self.event_tx.send(Event::StreamError { error }).await;
                    return;
                }
            },
            None => {
                let Some(active) = self.connections.active.clone() else {
                    let _ = self
                        .event_tx
                        .send(Event::StreamError {
                            error: "no active provider".into(),
                        })
                        .await;
                    return;
                };
                let provider_name = active.provider;
                let Some(model) = active.model else {
                    let _ = self
                        .event_tx
                        .send(Event::StreamError {
                            error: "no active model".into(),
                        })
                        .await;
                    return;
                };
                (provider_name, model)
            }
        };
        let client = match client_for(
            &mut self.clients,
            &mut self.connections,
            &self.event_tx,
            &provider_name,
        ) {
            Ok(c) => c.clone(),
            Err(e) => {
                let _ = self.event_tx.send(Event::StreamError { error: e }).await;
                return;
            }
        };
        let (
            mut prior,
            todo_records,
            stored_scene,
            announced_scene,
            session_id,
            seed_usage,
            prompt_attachments,
        ) = {
            let guard = s.lock().await;
            (
                match prior {
                    Some(prior) => prior,
                    None => guard.history_for_send(),
                },
                guard.tool_records.clone(),
                guard.scene.clone(),
                guard.announced_scene.clone(),
                guard.id,
                // Seed the measured compaction trigger with the last main
                // request's real usage so the first call of the turn is
                // anchored on measurement instead of a chars/4 estimate.
                guard.last_usage,
                // The prompt's attachments: the re-sent set the caller
                // resolved (a replayed turn's stored prompt attachments)
                // when present, else the newest message's metadata — the
                // prompt pushed just above or persisted by the caller.
                if !prompt_metas.is_empty() {
                    prompt_metas
                } else {
                    guard
                        .messages
                        .last()
                        .map(|m| m.attachments.clone())
                        .unwrap_or_default()
                },
            )
        };
        let scene = crate::scenes::Scene::resolve(&self.scenes, stored_scene.as_deref());
        // The scene announce: the current scene differs from the last
        // announced one only inside the deferral window after a mid-session
        // switch. The first request under the new scene injects the
        // interlude (what tells the model) and makes the switch durable;
        // updating the mirror keeps later requests interlude-free. A failed
        // persist leaves the mirror stale — the interlude still rides this
        // request, and the next one retries the write.
        let announce = stored_scene != announced_scene;
        if announce {
            match session_id {
                Some(id) => match self.store.set_scene(id, stored_scene.as_deref()).await {
                    Ok(()) => s.lock().await.announced_scene = stored_scene.clone(),
                    Err(e) => {
                        let _ = self
                            .event_tx
                            .send(Event::SceneError {
                                error: format!("failed to persist the scene: {e}"),
                            })
                            .await;
                    }
                },
                // No row yet (a pre-picked scene before its first turn):
                // the first turn's `create_session` records the scene, so
                // the mirror simply follows.
                None => s.lock().await.announced_scene = stored_scene.clone(),
            }
        }
        let todo_state = crate::tools::todos::TodoState::from_records(&todo_records);
        let agents_md = crate::context::load_agents_md(&self.workspace_root, &self.trust);
        let agents_budget = agents_md.remaining_budget();
        let loaded_context = agents_md.merged(crate::context::load_context_dir(
            &self.workspace_root,
            agents_budget,
            &self.trust,
        ));
        if !loaded_context.is_empty() && !self.context_announced {
            self.context_announced = true;
            let _ = self
                .event_tx
                .send(Event::ContextLoaded {
                    paths: loaded_context.files.clone(),
                })
                .await;
        }
        let base = match scene.prelude() {
            Some(prelude) => match self.skills.preamble_section() {
                Some(section) => format!("{prelude}\n\n{section}"),
                None => prelude.to_string(),
            },
            None => match self.skills.preamble_section() {
                Some(section) => format!("{AGENT_PREAMBLE}\n\n{section}"),
                None => AGENT_PREAMBLE.to_string(),
            },
        };
        let question_gate = (!self.headless).then(|| QuestionGate::new(self.question_tx.clone()));
        let passphrase_gate =
            (!self.headless).then(|| PassphraseGate::new(self.passphrase_tx.clone()));
        let (shell_tx, shell_rx) = tokio::sync::mpsc::channel::<crate::tools::ShellChunk>(64);
        let (progress_tx, progress_rx) =
            tokio::sync::mpsc::channel::<crate::tools::ToolProgressChunk>(64);
        let progress = crate::tools::ToolProgressTx::new(progress_tx);
        let file_locks = crate::tools::FileLocks::new();
        let tool_scene = scene.tools();
        // Connect the configured MCP servers before the roster is built so
        // their tools are offered this turn; a server that fails to connect
        // is skipped (surfacing of the failures arrives with the MCP
        // lifecycle events). Also snapshot the roster: the descriptor set is
        // read sync-side in `all_tools`.
        let (mcp_roster, _mcp_errors) = {
            let mut manager = self.mcp.lock().await;
            let mut errors = Vec::new();
            for name in manager.specs().keys().cloned().collect::<Vec<_>>() {
                if let Err(error) = manager.ensure_connected(&name).await {
                    errors.push(format!("MCP server '{name}': {error}"));
                }
            }
            // Surface the connect pass: connected servers (with their tool
            // counts) show in the sidebar, failures show their per-server
            // error line.
            let _ = self
                .event_tx
                .send(Event::McpStatus {
                    servers: manager.status_snapshot(),
                })
                .await;
            (manager.roster(), errors)
        };
        // The streaming target's catalog identity decides whether tool
        // results may carry image content (read_file's image arm) — computed
        // with the prompt-side attachment gate below.
        let catalog_provider = crate::catalog::providers();
        let catalog_provider = self
            .connections
            .providers
            .get(&provider_name)
            .and_then(|pc| pc.catalog_id())
            .and_then(|id| crate::catalog::find_provider(&catalog_provider, id))
            .cloned();
        let catalog_model = catalog_provider
            .as_ref()
            .and_then(|p| crate::catalog::find_model(p, &model));
        let accepts_tool_images =
            crate::attachments::supports_images(client.provider_type(), catalog_model);
        // What `enabled "auto"` keys off, and what `declare-builtin` hides: the
        // tools that come from configuration rather than from code — the
        // `tool` subprocess entries plus every connected MCP server's tools.
        let has_configured_tools = !self.config.tools.tools.is_empty()
            || mcp_roster.values().any(|roster| !roster.is_empty());
        // `auto` narrows codemode to the configured sources above, so the note
        // rides only the turns that actually offer the tool -- and in its `only`
        // form when a script is the only route to the roster.
        let codemode = self.codemode_wiring(has_configured_tools);
        let web_search_config = self.config.tools.effective_web_search();
        let web_search = web_search_config.as_ref();
        let base = preamble_notes(
            base,
            web_search.is_some(),
            !scene
                .subagents()
                .is_some_and(|subagents| subagents.disabled),
            self.headless,
            codemode.as_ref().map(|wiring| wiring.mode),
            scene.tool_concurrency(),
        );
        let preamble = crate::context::build_preamble(&base, &loaded_context);
        let tools = crate::tools::all_tools(
            self.lsp.clone(),
            file_locks.clone(),
            progress.clone(),
            crate::tools::ReadCache::new(),
            self.max_output_chars,
            self.max_output_bytes,
            question_gate,
            passphrase_gate.clone(),
            self.access.clone(),
            crate::tools::ShellOutputTx::new(shell_tx.clone()),
            self.shell.clone(),
            todo_state,
            &tool_scene,
            web_search,
            &crate::attachments::AttachmentSettings::from(&self.config.attachments),
            accepts_tool_images,
            &self.skills,
            &self.config.tools.tools,
            Some(&self.mcp),
            &mcp_roster,
            codemode,
        );
        // The turn's attribution: the resolved model's assisted-by code — the
        // catalog's `org/model` code when the model is known, else its
        // configured id (a custom model outside the catalog) — plus the scene
        // the request runs under. Persisted with the assistant row and
        // recorded in the session's per-model usage list when the turn
        // commits.
        let attribution = shuvarie_db::Attribution {
            model_code: crate::catalog::model_code_or_id(catalog_provider.as_ref(), &model),
            scene: stored_scene.clone(),
        };
        // Fit the request's attachments to the streaming target (capability
        // gate, text-only degradation, image budget) before any history
        // injection: see `crate::attachments::prepare_for_send`.
        let prompt_attachments = if !prompt_attachments.is_empty() {
            let report = match crate::attachments::prepare_for_send(
                &mut prior,
                &prompt_attachments,
                &model,
                accepts_tool_images,
                &crate::attachments::AttachmentSettings::from(&self.config.attachments),
            ) {
                Ok(report) => report,
                Err(error) => {
                    let _ = self.event_tx.send(Event::StreamError { error }).await;
                    return;
                }
            };
            if let Some(text) = report.notice_text() {
                let _ = self.event_tx.send(Event::AttachmentNotice { text }).await;
            }
            prompt_attachments
        } else {
            prompt_attachments
        };
        let blobs =
            crate::attachments::collect_blobs(&mut self.store, &prior, &prompt_attachments).await;
        let budget = context_budget(&self.config, catalog_provider.as_ref(), &model)
            .map(|b| b.preamble(shuvarie_llm::estimate_text_tokens(&preamble)));
        // Point `worker` shell checks at this turn's model and scene: unlike a
        // decision check, whose connection the config fixes once, a worker check
        // runs on the completion path and names a worker the active scene
        // defines. Refreshed every turn because either can change under it.
        if self.decisions.is_enabled() {
            self.decisions
                .set_worker_connection(&client, &model, &scene);
        }
        let worker_set = crate::agents::build_subagent(
            client.clone(),
            &model,
            self.lsp.clone(),
            file_locks,
            progress,
            self.worker_turns,
            self.max_output_chars,
            self.max_output_bytes,
            budget,
            crate::tools::ShellOutputTx::new(shell_tx),
            self.shell.clone(),
            self.access.clone(),
            passphrase_gate,
            &scene,
            web_search,
            &crate::attachments::AttachmentSettings::from(&self.config.attachments),
            accepts_tool_images,
            &self.skills,
        );
        // The scene's per-prompt hooks belong to a pending user *prompt*: a
        // resumed request may instead end on tool results or on the reply's own
        // prefill, which the model simply continues.
        let pending_prompt = prompt.is_user_prompt().then_some(prompt.content.as_str());
        let prior = crate::scenes::inject_history(&scene, &prior, pending_prompt, announce);
        let tool_concurrency = scene.tool_concurrency();
        // The request's own prompt carries the attachments the model should see
        // on it — the replayed prompt's, or none for a resumed tool-result /
        // prefill prompt.
        let prompt = ChatMsg {
            attachments: prompt_attachments,
            ..prompt
        };
        // This turn's request settings and run policy: rig's spec carries the
        // turn budget, and the run's tool concurrency (which rig keeps on the
        // run, not in the spec) rides beside it.
        let turn_spec = shuvarie_llm::TurnSpec {
            max_turns: Some(self.manager_turns),
            ..shuvarie_llm::TurnSpec::new()
        };
        let controlled = client
            .stream_controlled(
                &model,
                Some(&preamble),
                &prompt,
                &prior,
                &blobs,
                tools,
                worker_set.subagent,
                shuvarie_llm::TurnSettings {
                    spec: turn_spec,
                    context_budget: budget,
                    seed_usage,
                    tool_concurrency,
                },
            )
            .await;
        // The run loop cancels cooperatively through this handle: the run
        // persists its own partial turn at the next boundary.
        self.flow = Some(controlled.control);
        // Live `run_shell` output flows through the same merged turn stream as
        // the agent's own items, so a chunk is always processed after its call's
        // `ToolStart` (the sub-streams poll after the agent stream) and resolves
        // to its own call id in the stream loop.
        let stream = merge_turn_channels(controlled.stream, shell_rx, progress_rx);
        let tx = self.event_tx.clone();
        let session_shared = s.clone();
        let client_shared = client.clone();
        let store_shared = self.store.clone();
        let model_shared = model.clone();
        let worker_usage = worker_set.usage;
        let limits = compaction_settings(&self.config, catalog_provider.as_ref(), &model);
        let embedding_shared = self.embedding_setup.clone();
        let turn_state_shared = Arc::new(Mutex::new(TurnState {
            attribution: attribution.clone(),
            // A retry picks the interrupted reply row back up: the resumed
            // attempt appends to that row (its runs, calls and session index)
            // instead of starting a second reply under it.
            assistant_message_id: continuation.as_ref().map(|c| c.message_id),
            assistant_seq: continuation.as_ref().map_or(0, |c| c.seq),
            continuing_seq: continuation.as_ref().map(|c| c.seq),
            text_segments: continuation
                .as_ref()
                .map(|c| c.text_segments.clone())
                .unwrap_or_default(),
            pending_reasoning: continuation
                .as_ref()
                .map(|c| c.reasoning.clone())
                .unwrap_or_default(),
            tool_records: continuation
                .as_ref()
                .map(|c| c.tool_records.clone())
                .unwrap_or_default(),
            // The turn's clock: the prompt's accept time when the run loop has
            // one (and across a retry's resume, the original attempt's), else
            // now — a turn dispatched outside the send path still times
            // itself.
            started: Some(self.turn_started.unwrap_or_else(std::time::Instant::now)),
            ..TurnState::default()
        }));
        let stream_done = self.stream_done_tx.clone();
        let steer_shared = self.steer.clone();
        let deny_cut_shared = self.access.turn_cut().clone();
        deny_cut_shared.reset();
        self.turn_state = Some(turn_state_shared.clone());
        self.active_stream = Some(
            tokio::spawn(async move {
                stream_stream_to_events(
                    stream,
                    session_shared,
                    client_shared,
                    catalog_provider,
                    store_shared,
                    model_shared,
                    attribution,
                    limits,
                    worker_usage,
                    embedding_shared,
                    tx,
                    turn_state_shared,
                    stream_done,
                    steer_shared,
                    deny_cut_shared,
                    tool_concurrency,
                    continuation,
                )
                .await;
            })
            .abort_handle(),
        );
    }

    /// Resume the active path's last turn after a failed attempt, starting at
    /// the final branch node. The leaf stays where the failure left it — the
    /// interrupted assistant tip when the attempt streamed a reply, the user
    /// prompt when it failed before any output — so the partial reply stays on
    /// the active path and in the chat view (a retry must not hide or destroy
    /// the history after the last user prompt).
    ///
    /// A retry *continues* the interrupted turn rather than replaying it, and
    /// it does so without telling the model anything: the resumed request is
    /// the turn's own path re-sent, its last message promoted to the request's
    /// prompt ([`ResumePlan::of`]) — the tool results a tool batch would have
    /// continued from, or the reply's trailing text run as an assistant prefill
    /// so the model resumes that very sentence. A failure therefore costs the
    /// model nothing it had already done, and leaves no trace in its view of
    /// the conversation. With no reply row at all there is nothing to continue:
    /// the request replays the turn's stored prompt — its attachments included
    /// — with the history that precedes it ([`Session::last_turn_resume`]), and
    /// no prompt node is re-appended. Used by the auto-continue path after a
    /// context overflow and the turn-retry resume.
    ///
    /// The resumed attempt always fills the interrupted reply row when there is
    /// one ([`Session::resume_continuation`]), so the turn commits the single
    /// reply a turn that never failed would have written. The mode only decides
    /// what the pane shows: a [`ResumeMode::TurnRetry`] keeps its in-flight
    /// turn, an [`ResumeMode::Overflow`] reloads the compacted session first.
    async fn resume_last_turn(&mut self, mode: ResumeMode) {
        let Some(s) = &self.session else {
            return;
        };
        let Some(sid) = s.lock().await.id else {
            return;
        };
        let loaded = match self.store.load_session(sid).await {
            Ok(stored) => Session::from_stored(stored),
            Err(_) => return,
        };
        let Some(ResumePlan {
            prompt,
            prior,
            prompt_metas,
            continuation,
        }) = ResumePlan::of(&loaded)
        else {
            return;
        };
        let attachments =
            crate::attachments::resolve_stored_prepared(&mut self.store, prompt_metas).await;
        *s.lock().await = loaded.clone();
        // A retry keeps the pane's in-flight turn (the attempt was never
        // committed as interrupted), so the resumed output appends to it. The
        // overflow continue replaced the history under the turn, so the pane
        // reloads the compacted session.
        if mode == ResumeMode::Overflow {
            let _ = self
                .event_tx
                .send(Event::Forked {
                    session: loaded,
                    prompt: None,
                })
                .await;
        }
        self.self_replay_send(prompt, attachments, false, None, Some(prior), continuation)
            .await;
    }
}

/// Resolve a custom command's `model` spec (`<provider_kind>/<model>`) to the
/// provider connection id + model id to stream on. The provider entry comes
/// from the `default-providers` config: the last `use` entry whose connection
/// still exists and whose `kind` resolves to the requested type wins; with no
/// matching entry, the first configured provider of that type (lowest id) is
/// used. A failed resolution reports the reason as an error.
fn resolve_model_override(
    connections: &Connections,
    default_providers: &shuvarie_config::DefaultProvidersConfig,
    spec: &str,
) -> Result<(String, String), String> {
    let Some((type_name, model)) = crate::custom_commands::parse_model_spec(spec) else {
        return Err(format!(
            "invalid model `{spec}` (expected `<provider>/<model>`)"
        ));
    };
    let Some(target) = crate::catalog::parse_provider_kind(type_name) else {
        return Err(format!(
            "unknown provider type `{type_name}` in model `{spec}`"
        ));
    };
    for id in default_providers.use_ids.iter().rev() {
        if connections
            .providers
            .get(id)
            .is_some_and(|provider| crate::catalog::provider_kind(&provider.kind) == target)
        {
            return Ok((id.clone(), model.to_string()));
        }
    }
    for (id, provider) in &connections.providers {
        if crate::catalog::provider_kind(&provider.kind) == target {
            return Ok((id.clone(), model.to_string()));
        }
    }
    Err(format!(
        "no provider connection of type `{type_name}` is configured (for model `{model}`)"
    ))
}

async fn load_startup_session(
    store: &mut Store,
    session: &mut Option<Arc<Mutex<Session>>>,
    locked: &mut Option<uuid::Uuid>,
    event_tx: &Sender<Event>,
    startup: StartupSession,
) {
    let stored = match startup {
        StartupSession::None => return,
        StartupSession::MostRecent => match store.most_recent_session().await {
            Ok(stored) => stored,
            Err(e) => {
                let _ = event_tx
                    .send(Event::SessionError {
                        error: e.to_string(),
                    })
                    .await;
                return;
            }
        },
        StartupSession::Session(id) => match store.load_session(id).await {
            Ok(stored) => Some(stored),
            Err(e) => {
                let _ = event_tx
                    .send(Event::SessionError {
                        error: e.to_string(),
                    })
                    .await;
                return;
            }
        },
    };
    let Some(stored) = stored else { return };
    let id = stored.id;
    match store.acquire_session_lock(id, now_ms()).await {
        Ok(LockAcquire::Held) => {
            let _ = event_tx.send(Event::SessionLocked { id }).await;
            return;
        }
        Ok(_) => *locked = Some(id),
        Err(_) => {}
    }
    let loaded = Session::from_stored(stored);
    *session = Some(Arc::new(Mutex::new(loaded.clone())));
    let _ = event_tx
        .send(Event::SessionLoaded {
            id,
            title: loaded.title.clone().unwrap_or_default(),
            session: loaded,
        })
        .await;
}

async fn stream_busy(active_stream: &Option<AbortHandle>, event_tx: &Sender<Event>) -> bool {
    if active_stream.as_ref().is_some_and(|h| !h.is_finished()) {
        let _ = event_tx
            .send(Event::StreamError {
                error: "a reply is already streaming".into(),
            })
            .await;
        return true;
    }
    false
}

/// Stop one `/btw` side-question run and dismiss any asks it left pending.
/// The side run never persists anything, so aborting it outright is safe:
/// there is no row to settle and no partial to write.
async fn stop_side_question(
    ctx: &mut CoreCtx,
    id: u64,
    pending_permissions: &mut HashMap<u64, PendingPermission>,
    pending_passphrases: &mut HashMap<u64, PendingPassphrase>,
) {
    pending_permissions.retain(|_, (side, _)| *side != Some(id));
    pending_passphrases.retain(|_, (side, _)| *side != Some(id));
    if let Some(run) = ctx.side_runs.remove(&id) {
        run.flow.cancel();
        run.task.abort();
        let _ = run.task.await;
    }
}

/// Stop every `/btw` side-question run (shutdown): the core is going away and
/// no side tab can outlive it.
async fn stop_all_side_questions(ctx: &mut CoreCtx) {
    let runs: Vec<SideRun> = ctx.side_runs.drain().map(|(_, run)| run).collect();
    for run in &runs {
        run.flow.cancel();
        run.task.abort();
    }
    for run in runs {
        let _ = run.task.await;
    }
}

/// Cut the running stream and settle its in-flight state: persist the
/// partial turn as interrupted, dismiss pending asks, and surface the
/// cancellation. Returns `true` when a running stream was cut (the caller
/// then resets the steer signal); `false` while the stream is idle or already
/// self-cutting a steered dispatch (`FINALIZING`) — the ending task owns the
/// persist and still reports its outcome.
async fn cut_running_stream(
    ctx: &mut CoreCtx,
    pending_questions: &mut HashMap<u64, oneshot::Sender<AnswerResponse>>,
    pending_permissions: &mut HashMap<u64, PendingPermission>,
    pending_passphrases: &mut HashMap<u64, PendingPassphrase>,
) -> bool {
    let Some(handle) = ctx.active_stream.take() else {
        return false;
    };
    if handle.is_finished() {
        return false;
    }
    if ctx.steer.is_finalizing() {
        // The stream task is already cutting itself at an action boundary to
        // dispatch a steered prompt; it persists the turn and reports
        // `StreamOutcome::Preempted`. Keep the handle so the ending task still
        // counts as busy and don't abort it mid-persist.
        ctx.active_stream = Some(handle);
        return false;
    }
    let finishing = match &ctx.turn_state {
        Some(ts) => ts.lock().await.finishing,
        None => false,
    };
    if finishing {
        // The attempt is inside a terminal sequence (the reply commit, an
        // error/overflow persist, or compaction). Aborting mid-sequence would
        // tear the row or detach the compacted tail; let it finish and report.
        ctx.active_stream = Some(handle);
        return false;
    }
    handle.abort();
    ctx.flow = None;
    dismiss_pending_questions(pending_questions);
    dismiss_pending_permissions(pending_permissions);
    dismiss_pending_passphrases(pending_passphrases);
    persist_interrupted_turn(
        ctx.turn_state.take(),
        &mut ctx.store,
        &ctx.session,
        &ctx.event_tx,
    )
    .await;
    let _ = ctx.event_tx.send(Event::StreamCancelled).await;
    true
}

/// Wipe the steered queue (session-level transition) and tell the TUI to drop
/// its queued-prompt display.
/// A prompt queued behind a busy agent: the content, its resolved
/// attachments (prepared at submit time — see
/// [`crate::attachments::Prepared`]), and the per-turn model override.
type SteeredPrompt = (String, Vec<crate::attachments::Prepared>, Option<String>);

async fn clear_steered(
    steered: &mut Vec<SteeredPrompt>,
    steer: &SteerSignal,
    event_tx: &Sender<Event>,
) {
    steer.disarm();
    if steered.is_empty() {
        return;
    }
    steered.clear();
    let _ = event_tx.send(Event::SteeredCleared).await;
}

/// Settle all pending questions as dismissed (dropping the responder makes
/// the awaiting tool error out with "The user dismissed this question").
fn dismiss_pending_questions(
    pending_questions: &mut HashMap<u64, oneshot::Sender<AnswerResponse>>,
) {
    pending_questions.clear();
}

/// Settle all pending permission asks as denied (dropping the responder makes
/// the awaiting tool error out with a user-denied message).
fn dismiss_pending_permissions(pending_permissions: &mut HashMap<u64, PendingPermission>) {
    pending_permissions.clear();
}

/// Settle all pending GPG passphrase prompts as cancelled (dropping the
/// responder makes the terminal driver interrupt its command).
fn dismiss_pending_passphrases(pending_passphrases: &mut HashMap<u64, PendingPassphrase>) {
    pending_passphrases.clear();
}

fn client_for<'a>(
    clients: &'a mut HashMap<String, ProviderClient>,
    connections: &'a mut Connections,
    event_tx: &Sender<Event>,
    name: &str,
) -> Result<&'a ProviderClient, String> {
    if !clients.contains_key(name) {
        let pc = connections
            .providers
            .get(name)
            .ok_or_else(|| format!("provider '{name}' not found"))?;
        let client = build_client(pc, event_tx)?;
        clients.insert(name.to_string(), client);
    }
    Ok(clients.get(name).unwrap())
}

/// Whether `item` opens the next turn action while `action` has just
/// completed one — the boundary at which a queued steered prompt cuts in.
/// A boundary is a completed action followed by a different action starting:
/// mid-segment deltas (thinking streaming into more thinking, text into more
/// text) continue the running action and never cut, so a steered prompt is
/// sent after each completed action rather than mid-action. The first action
/// of a turn (Fresh) cannot be preempted and a running tool batch (Tools)
/// must settle first; bookkeeping items (usage, worker activity, empty
/// deltas) never start an action.
fn starts_action_after_boundary(item: &shuvarie_llm::StreamItem, action: &ActionPhase) -> bool {
    if matches!(action, ActionPhase::Fresh | ActionPhase::Tools) {
        return false;
    }
    let starting = match item {
        // Only the main agent's own items move its action: a subagent's inner
        // activity never cuts in a steered prompt.
        shuvarie_llm::StreamItem::Delta { text, parent: None } if !text.is_empty() => {
            Some(ActionPhase::Text)
        }
        shuvarie_llm::StreamItem::Reasoning { text, parent: None } if !text.is_empty() => {
            Some(ActionPhase::Thinking)
        }
        shuvarie_llm::StreamItem::ToolStart { parent: None, .. } => Some(ActionPhase::Tools),
        shuvarie_llm::StreamItem::SubagentStart { .. } => Some(ActionPhase::Tools),
        _ => None,
    };
    match (action, starting) {
        // Between actions any next main-stream action starting is the
        // boundary (the settle check below dispatches on completion alone).
        (ActionPhase::Between, Some(_)) => true,
        // Mid-segment deltas continue the running action; only an item
        // starting a different action means the running one completed.
        (ActionPhase::Thinking, Some(started)) => started != ActionPhase::Thinking,
        (ActionPhase::Text, Some(started)) => started != ActionPhase::Text,
        _ => false,
    }
}

/// Append a text run to a subagent spawn's inner chat: consecutive deltas
/// extend the trailing text item.
fn push_subagent_text(items: &mut Vec<SubagentItem>, text: &str) {
    match items.last_mut() {
        Some(SubagentItem::Text { text: existing }) => existing.push_str(text),
        _ => items.push(SubagentItem::Text {
            text: text.to_string(),
        }),
    }
}

/// Append a reasoning run to a subagent spawn's inner chat: consecutive deltas
/// extend the trailing reasoning item, whose duration follows `started`.
fn push_subagent_reasoning(
    items: &mut Vec<SubagentItem>,
    text: &str,
    started: &mut HashMap<String, std::time::Instant>,
    parent: &str,
) {
    if let Some(SubagentItem::Reasoning {
        text: existing,
        duration_ms,
    }) = items.last_mut()
    {
        existing.push_str(text);
        if let Some(at) = started.get(parent) {
            *duration_ms = at.elapsed().as_millis() as u64;
        }
        return;
    }
    let at = *started
        .entry(parent.to_string())
        .or_insert_with(std::time::Instant::now);
    items.push(SubagentItem::Reasoning {
        text: text.to_string(),
        duration_ms: at.elapsed().as_millis() as u64,
    });
}

/// Resolve a streamed shell chunk to the still-running `run_shell` call it
/// belongs to. Candidates are the pending calls of the chunk's agent (the main
/// map for `parent: None`, the subagent-spawn map otherwise) whose name and
/// serialized command match the chunk; a single match identifies the call, an
/// ambiguous or already-settled call stays unresolved.
fn resolve_shell_call(
    parent: &Option<String>,
    command: &str,
    pending_tool_args: &std::collections::HashMap<String, PendingTool>,
    pending_subagent_tools: &std::collections::HashMap<String, PendingTool>,
) -> Option<String> {
    let matched: Vec<&String> = match parent {
        None => pending_tool_args
            .iter()
            .filter(|(_, pending)| {
                pending.name == "run_shell"
                    && args_command(&pending.args_json).as_deref() == Some(command)
            })
            .map(|(id, _)| id)
            .collect(),
        Some(_) => pending_subagent_tools
            .iter()
            .filter(|(_, pending)| {
                &pending.parent == parent
                    && pending.name == "run_shell"
                    && args_command(&pending.args_json).as_deref() == Some(command)
            })
            .map(|(id, _)| id)
            .collect(),
    };
    match matched.as_slice() {
        [id] => Some((*id).clone()),
        _ => None,
    }
}

fn args_command(args_json: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(args_json)
        .ok()?
        .get("command")?
        .as_str()
        .map(str::to_owned)
}

/// Merge the turn's live side channels into the turn stream: `run_shell`'s
/// output chunks become `StreamItem`s the stream loop handles like any other
/// item. `select_all` polls the LLM/worker sub-streams first, so a call's
/// `ToolStart` is always processed before its own chunks and the chunk resolves
/// to its call id.
fn merge_turn_channels(
    stream: shuvarie_llm::StreamStream,
    shell_rx: tokio::sync::mpsc::Receiver<crate::tools::ShellChunk>,
    progress_rx: tokio::sync::mpsc::Receiver<crate::tools::ToolProgressChunk>,
) -> shuvarie_llm::StreamStream {
    let chunks = futures_util::stream::unfold(shell_rx, |mut rx| async move {
        let chunk = rx.recv().await?;
        Some((
            shuvarie_llm::StreamItem::ShellOutput {
                parent: chunk.parent,
                command: chunk.command,
                stdout: chunk.stdout,
                stderr: chunk.stderr,
            },
            rx,
        ))
    });
    // A tool's progress reports, delivered the moment they happen: the file
    // change so the TUI shows the diff while the tool may still be waiting on
    // the language server for diagnostics, and the wait itself so the block
    // can say what it is blocked on.
    let updates = futures_util::stream::unfold(progress_rx, |mut rx| async move {
        let chunk = rx.recv().await?;
        let item = match chunk.progress {
            crate::tools::ToolProgress::FileChange(file_change) => {
                shuvarie_llm::StreamItem::ToolFileChange {
                    tool: chunk.tool,
                    parent: chunk.parent,
                    call_id: chunk.call_id,
                    file_change,
                }
            }
            crate::tools::ToolProgress::Waiting(waiting_for) => {
                shuvarie_llm::StreamItem::ToolWaiting {
                    tool: chunk.tool,
                    parent: chunk.parent,
                    call_id: chunk.call_id,
                    waiting_for,
                }
            }
        };
        Some((item, rx))
    });
    Box::pin(futures_util::stream::select_all([
        stream,
        Box::pin(chunks),
        Box::pin(updates),
    ]))
}

/// Reset a promoted side-question call's timer: the wait in the concurrency
/// queue is not time the call spent running.
fn restart_side_pending_clock(
    call: &QueuedCall,
    pending_tool_args: &mut HashMap<String, PendingTool>,
    pending_subagent_tools: &mut HashMap<String, PendingTool>,
    pending_subagents: &mut HashMap<String, PendingSubagent>,
) {
    let now = std::time::Instant::now();
    for pending in [
        pending_tool_args.get_mut(&call.call_id),
        pending_subagent_tools.get_mut(&call.call_id),
    ]
    .into_iter()
    .flatten()
    {
        pending.started = now;
    }
    if let Some(pending) = pending_subagents.get_mut(&call.call_id) {
        pending.started = now;
    }
}

/// Forward one `/btw` side-question stream to the TUI as
/// [`Event::SideQuestion`]. This is the main turn loop's event mapping without
/// any persistence, session mutation, usage accounting, or compaction: a side
/// question is a detached fork whose only output is the panel.
async fn stream_side_question_to_events(
    id: u64,
    mut stream: shuvarie_llm::StreamStream,
    event_tx: Sender<Event>,
    tool_concurrency: usize,
    deny_cut: crate::permissions::DenyCut,
) {
    use futures_util::StreamExt;

    let mut pending_tool_args: HashMap<String, PendingTool> = HashMap::new();
    let mut pending_subagent_tools: HashMap<String, PendingTool> = HashMap::new();
    let mut pending_subagents: HashMap<String, PendingSubagent> = HashMap::new();
    let mut tool_gate = ToolGate::new(tool_concurrency);
    let mut streamed_text = false;
    let mut done = false;

    while let Some(item) = stream.next().await {
        match item {
            shuvarie_llm::StreamItem::Delta { text, parent } if !text.is_empty() => {
                if parent.is_none() {
                    streamed_text = true;
                }
                let event = match parent {
                    Some(parent) => SideQuestionEvent::SubagentText { parent, text },
                    None => SideQuestionEvent::Token { content: text },
                };
                let _ = event_tx.send(Event::SideQuestion { id, event }).await;
            }
            shuvarie_llm::StreamItem::Delta { .. } => {}
            shuvarie_llm::StreamItem::Reasoning { text, parent } if !text.is_empty() => {
                let event = match parent {
                    Some(parent) => SideQuestionEvent::SubagentReasoning { parent, text },
                    None => SideQuestionEvent::Reasoning { content: text },
                };
                let _ = event_tx.send(Event::SideQuestion { id, event }).await;
            }
            shuvarie_llm::StreamItem::Reasoning { .. } => {}
            shuvarie_llm::StreamItem::ToolStart {
                name,
                args,
                parent,
                call_id,
            } => {
                let started = std::time::Instant::now();
                let args_json = args.to_string();
                let waiting = match &parent {
                    Some(parent) => {
                        pending_subagent_tools.insert(
                            call_id.clone(),
                            PendingTool {
                                name: name.clone(),
                                parent: Some(parent.clone()),
                                args_json,
                                started,
                            },
                        );
                        !tool_gate.start(
                            ToolBatch::Subagent(parent.clone()),
                            QueuedCall {
                                call_id: call_id.clone(),
                                name: name.clone(),
                                parent: Some(parent.clone()),
                            },
                        )
                    }
                    None => {
                        pending_tool_args.insert(
                            call_id.clone(),
                            PendingTool {
                                name: name.clone(),
                                parent: None,
                                args_json,
                                started,
                            },
                        );
                        !tool_gate.start(
                            ToolBatch::Manager,
                            QueuedCall {
                                call_id: call_id.clone(),
                                name: name.clone(),
                                parent: None,
                            },
                        )
                    }
                };
                let _ = event_tx
                    .send(Event::SideQuestion {
                        id,
                        event: SideQuestionEvent::ToolStarted {
                            name,
                            args,
                            parent,
                            call_id,
                            waiting,
                        },
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::ToolResult {
                name,
                output,
                ok,
                parent,
                file_change,
                streams,
                call_id,
            } => {
                let duration_ms = if parent.is_some() {
                    pending_subagent_tools
                        .remove(&call_id)
                        .map(|pending| pending.started.elapsed().as_millis() as u64)
                        .unwrap_or_default()
                } else if name == shuvarie_llm::SUBAGENT_TOOL_NAME {
                    pending_subagents
                        .remove(&call_id)
                        .map(|pending| pending.started.elapsed().as_millis() as u64)
                        .unwrap_or_default()
                } else {
                    pending_tool_args
                        .remove(&call_id)
                        .map(|pending| pending.started.elapsed().as_millis() as u64)
                        .unwrap_or_default()
                };
                let batch = match &parent {
                    Some(parent) => ToolBatch::Subagent(parent.clone()),
                    None => ToolBatch::Manager,
                };
                let promoted = tool_gate.settle(batch, &call_id);
                let event = if parent.is_none() && name == shuvarie_llm::SUBAGENT_TOOL_NAME {
                    SideQuestionEvent::SubagentFinished {
                        ok,
                        output,
                        duration_ms,
                        call_id: call_id.clone(),
                    }
                } else {
                    SideQuestionEvent::ToolFinished {
                        name: name.clone(),
                        ok,
                        output,
                        parent,
                        file_change,
                        streams,
                        duration_ms,
                        call_id: call_id.clone(),
                    }
                };
                let _ = event_tx.send(Event::SideQuestion { id, event }).await;
                if let Some(call) = promoted {
                    restart_side_pending_clock(
                        &call,
                        &mut pending_tool_args,
                        &mut pending_subagent_tools,
                        &mut pending_subagents,
                    );
                    let _ = event_tx
                        .send(Event::SideQuestion {
                            id,
                            event: SideQuestionEvent::ToolRunning {
                                name: call.name,
                                parent: call.parent,
                                call_id: call.call_id,
                            },
                        })
                        .await;
                }
            }
            shuvarie_llm::StreamItem::SubagentStart {
                instruction,
                call_id,
            } => {
                let started = std::time::Instant::now();
                let args_json = serde_json::json!({ "instruction": instruction }).to_string();
                pending_subagents.insert(call_id.clone(), PendingSubagent { args_json, started });
                let waiting = !tool_gate.start(
                    ToolBatch::Manager,
                    QueuedCall {
                        call_id: call_id.clone(),
                        name: shuvarie_llm::SUBAGENT_TOOL_NAME.to_string(),
                        parent: None,
                    },
                );
                let _ = event_tx
                    .send(Event::SideQuestion {
                        id,
                        event: SideQuestionEvent::SubagentStarted {
                            instruction,
                            call_id,
                            waiting,
                        },
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::ShellOutput {
                parent,
                command,
                stdout,
                stderr,
            } => {
                let call_id = resolve_shell_call(
                    &parent,
                    &command,
                    &pending_tool_args,
                    &pending_subagent_tools,
                );
                let _ = event_tx
                    .send(Event::SideQuestion {
                        id,
                        event: SideQuestionEvent::ToolOutput {
                            tool: "run_shell".to_string(),
                            parent,
                            call_id,
                            stdout,
                            stderr,
                        },
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::ToolFileChange {
                tool,
                parent,
                call_id,
                file_change,
            } => {
                let _ = event_tx
                    .send(Event::SideQuestion {
                        id,
                        event: SideQuestionEvent::ToolFileChange {
                            tool,
                            parent,
                            call_id,
                            file_change,
                        },
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::ToolWaiting {
                tool,
                parent,
                call_id,
                waiting_for,
            } => {
                let _ = event_tx
                    .send(Event::SideQuestion {
                        id,
                        event: SideQuestionEvent::ToolWaiting {
                            tool,
                            parent,
                            call_id,
                            waiting_for,
                        },
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::Usage { .. } => {}
            shuvarie_llm::StreamItem::Done { text, .. } => {
                // A provider that reports its reply only in the final item
                // still reaches the panel: the fork has no persisted row to
                // fall back on.
                if !streamed_text && !text.is_empty() {
                    streamed_text = true;
                    let _ = event_tx
                        .send(Event::SideQuestion {
                            id,
                            event: SideQuestionEvent::Token { content: text },
                        })
                        .await;
                }
                done = true;
            }
            shuvarie_llm::StreamItem::Cancelled { .. } => {
                let _ = event_tx
                    .send(Event::SideQuestion {
                        id,
                        event: SideQuestionEvent::Cancelled,
                    })
                    .await;
                return;
            }
            shuvarie_llm::StreamItem::Error { message, .. } => {
                let _ = event_tx
                    .send(Event::SideQuestion {
                        id,
                        event: SideQuestionEvent::Error { error: message },
                    })
                    .await;
                return;
            }
            shuvarie_llm::StreamItem::Overflow => {
                let _ = event_tx
                    .send(Event::SideQuestion {
                        id,
                        event: SideQuestionEvent::Error {
                            error: "side question exceeded the context budget".into(),
                        },
                    })
                    .await;
                return;
            }
        }
        if deny_cut.is_set() {
            deny_cut.take();
            let _ = event_tx
                .send(Event::SideQuestion {
                    id,
                    event: SideQuestionEvent::Cancelled,
                })
                .await;
            return;
        }
    }
    if done {
        let _ = event_tx
            .send(Event::SideQuestion {
                id,
                event: SideQuestionEvent::Done,
            })
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_stream_to_events(
    mut stream: shuvarie_llm::StreamStream,
    session: Arc<Mutex<Session>>,
    client: ProviderClient,
    catalog_provider: Option<selune::Provider>,
    mut store: Store,
    model: String,
    attribution: shuvarie_db::Attribution,
    limits: crate::compaction::CompactionSettings,
    worker_usage: Arc<std::sync::Mutex<shuvarie_llm::TokenUsage>>,
    embedding_setup: Option<EmbeddingSetup>,
    event_tx: Sender<Event>,
    turn_state: Arc<Mutex<TurnState>>,
    stream_done_tx: Sender<StreamOutcome>,
    steer: SteerSignal,
    deny_cut: crate::permissions::DenyCut,
    tool_concurrency: usize,
    continuation: Option<Continuation>,
) {
    use futures_util::StreamExt;

    // A retry appends to the interrupted reply row: its runs, reasoning, calls
    // and session index seed this attempt's accumulators, so the row ends up
    // holding the whole turn — the partial the cut attempt streamed plus what
    // this attempt adds — rather than a second reply row appearing under it.
    let continuation_seq = continuation.as_ref().map(|c| c.seq);
    let mut assistant_message_id: Option<u64> = continuation.as_ref().map(|c| c.message_id);
    let mut assistant_seq: u64 = continuation.as_ref().map_or(0, |c| c.seq);
    let mut pending_reasoning: Vec<shuvarie_db::ReasoningSegment> = continuation
        .as_ref()
        .map(|c| c.reasoning.clone())
        .unwrap_or_default();
    let mut reasoning_started: Option<std::time::Instant> = None;
    let mut text_segments: Vec<shuvarie_db::TextSegment> = continuation
        .as_ref()
        .map(|c| c.text_segments.clone())
        .unwrap_or_default();
    // The resumed attempt's first run either continues the reply mid-sentence
    // — the request re-sent the trailing run as an assistant prefill, so the
    // text joins with no gap — or opens a new run after the tool batch the cut
    // attempt's last run ended on, where a fresh paragraph is what separates
    // two runs of one turn. The seam travels inside the first delta, so the
    // TUI's blocks and the stored runs join exactly like the reply's text.
    let mut text_seam = continuation.as_ref().is_some_and(|c| !c.prefilled)
        && text_segments
            .iter()
            .rev()
            .find(|segment| !segment.text.is_empty())
            .is_some_and(|segment| !segment.text.ends_with('\n'));
    let mut reasoning_seam = pending_reasoning
        .iter()
        .rev()
        .find(|segment| !segment.text.is_empty())
        .is_some_and(|segment| !segment.text.ends_with('\n'));
    let mut turn_tool_records: Vec<crate::tool_record::ToolRecord> = continuation
        .as_ref()
        .map(|c| c.tool_records.clone())
        .unwrap_or_default();
    let mut tool_seq: u64 = turn_tool_records.len() as u64;
    // Whether this attempt streamed any text delta of its own; a provider that
    // reports the reply only in its final item needs that text kept.
    let mut streamed_text = false;
    // Whether this attempt got anywhere at all, reported with a retryable
    // failure so the run loop can tell a chain of back-to-back failures from a
    // turn that is merely being interrupted between steps (see
    // [`shows_progress`]).
    let mut progressed = false;
    let mut pending_tool_args: std::collections::HashMap<String, PendingTool> =
        std::collections::HashMap::new();
    // Subagent-internal tool calls tracked apart from the main agent's batch:
    // a subagent's rig run can wedge its own pair (erroring mid-tool) or a
    // result can straggle past the spawn's result on the merged stream, and
    // neither may keep the main batch from settling.
    let mut pending_subagent_tools: std::collections::HashMap<String, PendingTool> =
        std::collections::HashMap::new();
    // The subagent spawns in flight, keyed by the spawn's call id: the
    // `subagent` call's args (its instruction) and start time.
    let mut pending_subagents: std::collections::HashMap<String, PendingSubagent> =
        std::collections::HashMap::new();
    // Which inner tool item of which spawn's transcript a call id addresses,
    // so a result fills in the placeholder its start pushed.
    let mut subagent_tool_items: std::collections::HashMap<String, (String, usize)> =
        std::collections::HashMap::new();
    // When the trailing reasoning run of each spawn started, so its duration
    // is measured as it streams.
    let mut subagent_reasoning_started: std::collections::HashMap<String, std::time::Instant> =
        std::collections::HashMap::new();
    // Which calls of each rig tool batch hold a concurrency slot and which are
    // queued behind them, so an announced call is shown running only once it
    // really is (see [`ToolGate`]).
    let mut tool_gate = ToolGate::new(tool_concurrency);
    let mut outcome = StreamOutcome::Finished;
    // Set when the manager stream reaches `Done`. Sending `Event::StreamDone`
    // is deferred until the merged stream is exhausted, so worker receiver
    // items queued behind it (a slow subagent's final tool results) are
    // delivered to the TUI before the turn is committed.
    let mut done: Option<(String, TokenUsage)> = None;
    // The turn's last main-stream request usage, recorded from each
    // `StreamItem::Usage` the main stream reports (one per completed provider
    // call). This — not the `Done` item's usage, which rig aggregates across
    // every call the run made — is what describes the request the next turn
    // has to fit in the context window, so it is the value persisted on the
    // reply row and restored as the session's usage anchor.
    let mut main_request_usage: Option<TokenUsage> = None;
    // Which turn action the main stream is in. Worker-internal activity and
    // bookkeeping items (usage) never move it, so steering can only cut in
    // between the agent's own actions.
    let mut action = ActionPhase::Fresh;

    while let Some(item) = stream.next().await {
        if starts_action_after_boundary(&item, &action) && steer.is_armed() && steer.begin_preempt()
        {
            done = None;
            outcome = cut_turn_cancelled(&turn_state, &mut store, &session, &event_tx).await;
            break;
        }
        // Decided before the item's own arm consumes it.
        progressed |= shows_progress(&item);
        match item {
            shuvarie_llm::StreamItem::Delta { text, parent } if !text.is_empty() => {
                if let Some(parent) = parent {
                    // A subagent's own reply text: its inner chat grows, and the
                    // drawer shows it live. It never joins the main reply.
                    {
                        let mut ts = turn_state.lock().await;
                        let items = ts.subagent_transcripts.entry(parent.clone()).or_default();
                        push_subagent_text(items, &text);
                        subagent_reasoning_started.remove(&parent);
                    }
                    let _ = event_tx.send(Event::SubagentText { parent, text }).await;
                } else {
                    let text = if std::mem::take(&mut text_seam) {
                        resume_seam(&text)
                    } else {
                        text
                    };
                    streamed_text = true;
                    let after_tool = turn_tool_records.len() as u64;
                    match text_segments.last_mut() {
                        Some(segment) if segment.after_tool == after_tool => {
                            segment.text.push_str(&text);
                        }
                        _ => {
                            text_segments.push(shuvarie_db::TextSegment {
                                after_tool,
                                text: text.clone(),
                            });
                        }
                    }
                    {
                        let mut ts = turn_state.lock().await;
                        ts.text_segments = text_segments.clone();
                    }
                    let _ = event_tx.send(Event::TokenReceived { content: text }).await;
                    action = ActionPhase::Text;
                }
            }
            shuvarie_llm::StreamItem::Delta { .. } => {}
            shuvarie_llm::StreamItem::Reasoning { text, parent } if !text.is_empty() => {
                if let Some(parent) = parent {
                    {
                        let mut ts = turn_state.lock().await;
                        let items = ts.subagent_transcripts.entry(parent.clone()).or_default();
                        push_subagent_reasoning(
                            items,
                            &text,
                            &mut subagent_reasoning_started,
                            &parent,
                        );
                    }
                    let _ = event_tx
                        .send(Event::SubagentReasoning { parent, text })
                        .await;
                } else {
                    let text = if std::mem::take(&mut reasoning_seam) {
                        resume_seam(&text)
                    } else {
                        text
                    };
                    let after_tool = turn_tool_records.len() as u64;
                    let now = std::time::Instant::now();
                    match pending_reasoning.last_mut() {
                        Some(segment) if segment.after_tool == after_tool => {
                            segment.text.push_str(&text);
                        }
                        _ => {
                            pending_reasoning.push(shuvarie_db::ReasoningSegment {
                                after_tool,
                                text: text.clone(),
                                duration_ms: 0,
                            });
                            reasoning_started = Some(now);
                        }
                    }
                    if let (Some(segment), Some(started)) =
                        (pending_reasoning.last_mut(), reasoning_started)
                    {
                        segment.duration_ms = started.elapsed().as_millis() as u64;
                    }
                    {
                        let mut ts = turn_state.lock().await;
                        ts.pending_reasoning = pending_reasoning.clone();
                    }
                    let _ = event_tx
                        .send(Event::ReasoningReceived { content: text })
                        .await;
                    action = ActionPhase::Thinking;
                }
            }
            shuvarie_llm::StreamItem::Reasoning { .. } => {}
            shuvarie_llm::StreamItem::ToolStart {
                name,
                args,
                parent,
                call_id,
            } => {
                let started = std::time::Instant::now();
                let parent = match parent {
                    Some(parent) => parent,
                    None => {
                        pending_tool_args.insert(
                            call_id.clone(),
                            PendingTool {
                                name: name.clone(),
                                parent: None,
                                args_json: args.to_string(),
                                started,
                            },
                        );
                        ensure_assistant_row(
                            &mut assistant_message_id,
                            &mut assistant_seq,
                            &session,
                            &mut store,
                            &pending_reasoning,
                            &attribution,
                            &event_tx,
                        )
                        .await;
                        {
                            let mut ts = turn_state.lock().await;
                            ts.assistant_message_id = assistant_message_id;
                            ts.assistant_seq = assistant_seq;
                            ts.pending_tools.push(PendingToolCall {
                                call_id: call_id.clone(),
                                name: name.clone(),
                                args_json: args.to_string(),
                                started,
                            });
                        }
                        let waiting = !tool_gate.start(
                            ToolBatch::Manager,
                            QueuedCall {
                                call_id: call_id.clone(),
                                name: name.clone(),
                                parent: None,
                            },
                        );
                        let _ = event_tx
                            .send(Event::ToolStarted {
                                name,
                                args,
                                parent: None,
                                call_id,
                                waiting,
                            })
                            .await;
                        action = ActionPhase::Tools;
                        continue;
                    }
                };
                // A subagent's own tool call: it grows that spawn's inner chat
                // (as a not-yet-returned item until its result arrives) and
                // never joins the main agent's tool records.
                let args_json = args.to_string();
                let index = {
                    let mut ts = turn_state.lock().await;
                    let items = ts.subagent_transcripts.entry(parent.clone()).or_default();
                    items.push(SubagentItem::Tool {
                        name: name.clone(),
                        args_json: args_json.clone(),
                        output: String::new(),
                        stderr: String::new(),
                        ok: false,
                        // Still running: a transcript snapshotted before its
                        // result stays marked killed.
                        killed: true,
                        duration_ms: 0,
                        file_change: None,
                    });
                    items.len() - 1
                };
                subagent_reasoning_started.remove(&parent);
                subagent_tool_items.insert(call_id.clone(), (parent.clone(), index));
                pending_subagent_tools.insert(
                    call_id.clone(),
                    PendingTool {
                        name: name.clone(),
                        parent: Some(parent.clone()),
                        args_json,
                        started,
                    },
                );
                let waiting = !tool_gate.start(
                    ToolBatch::Subagent(parent.clone()),
                    QueuedCall {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        parent: Some(parent.clone()),
                    },
                );
                let _ = event_tx
                    .send(Event::ToolStarted {
                        name,
                        args,
                        parent: Some(parent),
                        call_id,
                        waiting,
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::ToolResult {
                name,
                output,
                ok,
                parent,
                file_change,
                streams,
                call_id,
            } => {
                let (fc_json, original, new) = serialize_file_change(&file_change);
                let (display_output, display_stderr) = match &streams {
                    Some(s) => (s.stdout.clone(), s.stderr.clone()),
                    None => (output.clone(), String::new()),
                };
                if let Some(parent) = parent {
                    // A subagent's own tool call returned: fill in the item its
                    // start pushed, and show the result in the drawer.
                    let duration_ms = pending_subagent_tools
                        .remove(&call_id)
                        .map(|pending| pending.started.elapsed().as_millis() as u64)
                        .unwrap_or_default();
                    {
                        let mut ts = turn_state.lock().await;
                        let args_json =
                            subagent_tool_items
                                .remove(&call_id)
                                .and_then(|(spawn, index)| {
                                    let items = ts.subagent_transcripts.get_mut(&spawn)?;
                                    let slot = items.get_mut(index)?;
                                    if let SubagentItem::Tool { args_json, .. } = slot {
                                        Some((spawn, index, args_json.clone()))
                                    } else {
                                        None
                                    }
                                });
                        if let Some((spawn, index, args_json)) = args_json
                            && let Some(items) = ts.subagent_transcripts.get_mut(&spawn)
                            && let Some(slot) = items.get_mut(index)
                        {
                            *slot = SubagentItem::Tool {
                                name: name.clone(),
                                args_json,
                                output: display_output.clone(),
                                stderr: display_stderr.clone(),
                                ok,
                                killed: false,
                                duration_ms,
                                file_change: file_change.clone(),
                            };
                        }
                    }
                    let promoted = tool_gate.settle(ToolBatch::Subagent(parent.clone()), &call_id);
                    let _ = event_tx
                        .send(Event::ToolFinished {
                            name,
                            ok,
                            output,
                            parent: Some(parent),
                            file_change,
                            streams,
                            duration_ms,
                            call_id,
                        })
                        .await;
                    if let Some(call) = promoted {
                        restart_promoted_clock(
                            &call,
                            &mut pending_tool_args,
                            &mut pending_subagent_tools,
                            &mut pending_subagents,
                            &turn_state,
                        )
                        .await;
                        announce_tool_running(&event_tx, call).await;
                    }
                    continue;
                }
                if name == shuvarie_llm::SUBAGENT_TOOL_NAME {
                    // The subagent spawn answered: its report is the call's
                    // output, and its inner chat persisted with the call.
                    let pending = pending_subagents.remove(&call_id);
                    let (args_json, duration_ms) = match pending {
                        Some(pending) => (
                            pending.args_json,
                            pending.started.elapsed().as_millis() as u64,
                        ),
                        None => (String::new(), 0),
                    };
                    let transcript = {
                        let mut ts = turn_state.lock().await;
                        ts.pending_tools
                            .retain(|pending| pending.call_id != call_id);
                        ts.subagent_transcripts.remove(&call_id).unwrap_or_default()
                    };
                    subagent_reasoning_started.remove(&call_id);
                    if let Some(msg_id) = assistant_message_id {
                        let session_id = session.lock().await.id;
                        if let Some(sid) = session_id {
                            let _ = store
                                .append_tool_call(
                                    sid,
                                    msg_id,
                                    tool_seq,
                                    &name,
                                    &args_json,
                                    &display_output,
                                    &display_stderr,
                                    ok,
                                    false,
                                    None,
                                    &fc_json,
                                    original.as_deref(),
                                    new.as_deref(),
                                    duration_ms,
                                    &crate::tool_record::encode_transcript(&transcript),
                                )
                                .await;
                        }
                        tool_seq += 1;
                    }
                    turn_tool_records.push(crate::tool_record::ToolRecord {
                        name: name.clone(),
                        args_json,
                        output: display_output,
                        stderr: display_stderr,
                        ok,
                        killed: false,
                        worker: None,
                        message_id: assistant_message_id.unwrap_or_default(),
                        message_seq: assistant_seq,
                        file_change,
                        original_content: original,
                        new_content: new,
                        duration_ms,
                        transcript,
                    });
                    {
                        let mut ts = turn_state.lock().await;
                        ts.tool_records = turn_tool_records.clone();
                    }
                    let promoted = tool_gate.settle(ToolBatch::Manager, &call_id);
                    let _ = event_tx
                        .send(Event::SubagentFinished {
                            ok,
                            output,
                            duration_ms,
                            call_id,
                        })
                        .await;
                    if let Some(call) = promoted {
                        restart_promoted_clock(
                            &call,
                            &mut pending_tool_args,
                            &mut pending_subagent_tools,
                            &mut pending_subagents,
                            &turn_state,
                        )
                        .await;
                        announce_tool_running(&event_tx, call).await;
                    }
                    action = if pending_tool_args.is_empty() && pending_subagents.is_empty() {
                        ActionPhase::Between
                    } else {
                        ActionPhase::Tools
                    };
                    continue;
                }
                let (args_json, duration_ms) = match pending_tool_args.remove(&call_id) {
                    Some(pending) => (
                        pending.args_json,
                        pending.started.elapsed().as_millis() as u64,
                    ),
                    None => (String::new(), 0),
                };
                if let Some(msg_id) = assistant_message_id {
                    let session_id = session.lock().await.id;
                    if let Some(sid) = session_id {
                        let _ = store
                            .append_tool_call(
                                sid,
                                msg_id,
                                tool_seq,
                                &name,
                                &args_json,
                                &display_output,
                                &display_stderr,
                                ok,
                                false,
                                None,
                                &fc_json,
                                original.as_deref(),
                                new.as_deref(),
                                duration_ms,
                                "",
                            )
                            .await;
                    }
                    tool_seq += 1;
                }
                turn_tool_records.push(crate::tool_record::ToolRecord {
                    name: name.clone(),
                    args_json,
                    output: display_output,
                    stderr: display_stderr,
                    ok,
                    killed: false,
                    worker: None,
                    message_id: assistant_message_id.unwrap_or_default(),
                    message_seq: assistant_seq,
                    file_change: file_change.clone(),
                    original_content: original.clone(),
                    new_content: new.clone(),
                    duration_ms,
                    transcript: Vec::new(),
                });
                {
                    let mut ts = turn_state.lock().await;
                    ts.pending_tools
                        .retain(|pending| pending.call_id != call_id);
                    ts.tool_records = turn_tool_records.clone();
                }
                let promoted = tool_gate.settle(ToolBatch::Manager, &call_id);
                let _ = event_tx
                    .send(Event::ToolFinished {
                        name,
                        ok,
                        output,
                        parent: None,
                        file_change,
                        streams,
                        duration_ms,
                        call_id,
                    })
                    .await;
                // Announced after the settled call, so the status row ends up
                // naming the tool that is running now rather than the one that
                // just returned.
                if let Some(call) = promoted {
                    restart_promoted_clock(
                        &call,
                        &mut pending_tool_args,
                        &mut pending_subagent_tools,
                        &mut pending_subagents,
                        &turn_state,
                    )
                    .await;
                    announce_tool_running(&event_tx, call).await;
                }
                action = if pending_tool_args.is_empty() && pending_subagents.is_empty() {
                    ActionPhase::Between
                } else {
                    ActionPhase::Tools
                };
            }
            shuvarie_llm::StreamItem::SubagentStart {
                instruction,
                call_id,
            } => {
                // A `subagent` spawn opened: it is a tool call of the main
                // agent's own batch (so it queues against the same concurrency
                // budget) and its inner chat is tracked under its call id.
                let started = std::time::Instant::now();
                let args_json = serde_json::json!({ "instruction": instruction }).to_string();
                ensure_assistant_row(
                    &mut assistant_message_id,
                    &mut assistant_seq,
                    &session,
                    &mut store,
                    &pending_reasoning,
                    &attribution,
                    &event_tx,
                )
                .await;
                {
                    let mut ts = turn_state.lock().await;
                    ts.assistant_message_id = assistant_message_id;
                    ts.assistant_seq = assistant_seq;
                    ts.pending_tools.push(PendingToolCall {
                        call_id: call_id.clone(),
                        name: shuvarie_llm::SUBAGENT_TOOL_NAME.to_string(),
                        args_json: args_json.clone(),
                        started,
                    });
                    ts.subagent_transcripts.entry(call_id.clone()).or_default();
                }
                let waiting = !tool_gate.start(
                    ToolBatch::Manager,
                    QueuedCall {
                        call_id: call_id.clone(),
                        name: shuvarie_llm::SUBAGENT_TOOL_NAME.to_string(),
                        parent: None,
                    },
                );
                pending_subagents.insert(call_id.clone(), PendingSubagent { args_json, started });
                let _ = event_tx
                    .send(Event::SubagentStarted {
                        instruction,
                        call_id,
                        waiting,
                    })
                    .await;
                action = ActionPhase::Tools;
            }
            shuvarie_llm::StreamItem::ShellOutput {
                parent,
                command,
                stdout,
                stderr,
            } => {
                // The chunk belongs to one specific `run_shell` call: resolve
                // it against the still-running calls' args (keyed by call id)
                // so concurrent shells of one agent stream into their own
                // blocks. Ambiguous (two identical commands) or already-settled
                // calls resolve to `None`; the UI then falls back to the
                // parent+name match.
                let call_id = resolve_shell_call(
                    &parent,
                    &command,
                    &pending_tool_args,
                    &pending_subagent_tools,
                );
                let _ = event_tx
                    .send(Event::ToolOutput {
                        tool: "run_shell".to_string(),
                        parent,
                        call_id,
                        stdout,
                        stderr,
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::ToolFileChange {
                tool,
                parent,
                call_id,
                file_change,
            } => {
                // The write has landed; let the UI show the diff now while the
                // tool may still be waiting on the language server for
                // diagnostics. `ToolFinished` carries the same change again.
                let _ = event_tx
                    .send(Event::ToolFileChange {
                        tool,
                        parent,
                        call_id,
                        file_change,
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::ToolWaiting {
                tool,
                parent,
                call_id,
                waiting_for,
            } => {
                // The call is blocked on something external (the language
                // server publishing diagnostics): let its block show what it
                // is waiting for until the result arrives.
                let _ = event_tx
                    .send(Event::ToolWaiting {
                        tool,
                        parent,
                        call_id,
                        waiting_for,
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::Usage { usage, parent } => {
                let cost = catalog_provider
                    .as_ref()
                    .map(|p| crate::catalog::estimate_cost(p, &model, &usage))
                    .unwrap_or(0.0);
                // Every request reports its context footprint, subagents
                // included: the sidebar's occupancy display anchors on the
                // latest one, whoever ran it. Only a main-stream request
                // describes the conversation itself, though, so the measured
                // compaction trigger and the reply row's persisted request
                // payload stay main-only — a subagent's conversation is its
                // own and must not re-anchor them.
                let footprint = shuvarie_llm::context_footprint(&usage);
                if parent.is_none() && footprint > 0 {
                    // Keep the session's live anchor in step with the last
                    // completed main request: the next turn seeds its
                    // measured compaction trigger and the sidebar's restored
                    // context anchor from it, and the reply row persists it
                    // as the turn's request usage.
                    main_request_usage = Some(usage);
                    session.lock().await.last_usage = Some(usage);
                }
                let context_tokens = (footprint > 0).then_some(footprint);
                let _ = event_tx
                    .send(Event::UsageUpdate {
                        usage,
                        cost,
                        context_tokens,
                    })
                    .await;
            }
            shuvarie_llm::StreamItem::Done { mut text, usage } => {
                // The model's reply is complete: from here on the task only
                // drains stragglers and commits. A cancel must not abort that
                // commit, so the turn is marked finishing before anything can
                // race it.
                turn_state.lock().await.finishing = true;
                // A provider that reports the reply only in its final item
                // (no text deltas) still gets it into the run list, after the
                // partial's text a retry continues.
                if continuation_seq.is_some() && !streamed_text && !text.is_empty() {
                    if std::mem::take(&mut text_seam) {
                        text = resume_seam(&text);
                    }
                    let after_tool = turn_tool_records.len() as u64;
                    match text_segments.last_mut() {
                        Some(segment) if segment.after_tool == after_tool => {
                            segment.text.push_str(&text);
                        }
                        _ => text_segments.push(shuvarie_db::TextSegment {
                            after_tool,
                            text: text.clone(),
                        }),
                    }
                }
                // A continued turn joins the runs instead of using the
                // attempt's own final text: the runs already carry the partial
                // reply the retry picked up. A run whose final item is its only
                // text falls back to the runs too.
                let text = if !text_segments.is_empty()
                    && (continuation_seq.is_some() || text.is_empty())
                {
                    shuvarie_db::join_text_segments(&text_segments)
                } else {
                    text
                };
                done = Some((text, usage));
                // Keep consuming: `select_all` continues past the ended main
                // stream and drains the worker receivers before returning
                // `None`.
            }
            shuvarie_llm::StreamItem::Cancelled { reason } => {
                // A cooperative cancel is a user cut, not a failure: persist
                // the partial turn as interrupted and let the run loop
                // dispatch whatever was steered behind it. `finishing` blocks
                // an abort racing this persist.
                let _ = reason;
                turn_state.lock().await.finishing = true;
                persist_interrupted_turn(
                    Some(turn_state.clone()),
                    &mut store,
                    &Some(session.clone()),
                    &event_tx,
                )
                .await;
                let _ = event_tx.send(Event::StreamCancelled).await;
                done = None;
                outcome = StreamOutcome::Cancelled;
                break;
            }
            shuvarie_llm::StreamItem::Error { message, reason } => {
                let (pending_tools, subagent_transcripts) = {
                    let mut ts = turn_state.lock().await;
                    ts.finishing = true;
                    (ts.pending_tools.clone(), ts.subagent_transcripts.clone())
                };
                persist_stream_error(
                    assistant_message_id,
                    assistant_seq,
                    continuation_seq,
                    &text_segments,
                    &pending_reasoning,
                    &turn_tool_records,
                    &pending_tools,
                    &subagent_transcripts,
                    tool_seq,
                    &session,
                    &mut store,
                    &attribution,
                    &event_tx,
                )
                .await;
                done = None;
                outcome = StreamOutcome::RetryableFailure {
                    reason,
                    message,
                    progressed,
                };
                break;
            }
            shuvarie_llm::StreamItem::Overflow => {
                // Compaction and the persist below are a terminal sequence: no
                // cancel may abort them between the summary append, the tail
                // reparent and the leaf restore.
                let (pending_tools, subagent_transcripts) = {
                    let mut ts = turn_state.lock().await;
                    ts.finishing = true;
                    (ts.pending_tools.clone(), ts.subagent_transcripts.clone())
                };
                persist_stream_error(
                    assistant_message_id,
                    assistant_seq,
                    continuation_seq,
                    &text_segments,
                    &pending_reasoning,
                    &turn_tool_records,
                    &pending_tools,
                    &subagent_transcripts,
                    tool_seq,
                    &session,
                    &mut store,
                    &attribution,
                    &event_tx,
                )
                .await;
                let _ = event_tx
                    .send(Event::StreamError {
                        error:
                            "context budget exceeded — compacting session history and continuing"
                                .into(),
                    })
                    .await;
                // Run compaction: summarize the head of the active path so
                // the next turn sends [summary, tail] instead of the full
                // history. The summary is inserted into the chain at the cut
                // point, the first tail message reparented under it, and the
                // leaf returned to the pre-compaction tip so the resume
                // below finds the interrupted turn's partial reply as the
                // active tip: the retry continues that reply, keeping the
                // partial on the active path.
                let mut compacted = false;
                if let Some(sid) = session.lock().await.id {
                    match compact_active_path(
                        &mut store,
                        sid,
                        &client,
                        &model,
                        limits,
                        None,
                        Some(&event_tx),
                    )
                    .await
                    {
                        Ok(spliced) => compacted = spliced,
                        Err(e) => {
                            let _ = event_tx
                                .send(Event::StreamError {
                                    error: format!("compaction failed: {e}"),
                                })
                                .await;
                        }
                    }
                }
                outcome = StreamOutcome::Overflowed { compacted };
                done = None;
                break;
            }
        }
        // A settled tool batch is itself a completed action: dispatch the
        // queued prompt right here instead of waiting for the next request's
        // first item (provider latency can silence the stream for seconds).
        // Skipped once the final `Done` was seen so a finished turn still
        // commits cleanly, and while a worker-internal result is still
        // straggling so it surfaces before the cut (a leaked one never
        // settles and must not wedge the phase).
        if done.is_none()
            && matches!(action, ActionPhase::Between)
            && pending_subagent_tools.is_empty()
            && steer.is_armed()
            && steer.begin_preempt()
        {
            done = None;
            outcome = cut_turn_cancelled(&turn_state, &mut store, &session, &event_tx).await;
            break;
        }
        // A permission denial (rule deny or user rejection) ends the turn
        // like a user cancel: the denied call's result was just persisted, so
        // the denial reason stays visible in its block. Skipped once the
        // final `Done` was seen so a straggling worker denial cannot discard
        // a finished turn's reply.
        if done.is_none() && deny_cut.is_set() {
            deny_cut.take();
            done = None;
            outcome = cut_turn_cancelled(&turn_state, &mut store, &session, &event_tx).await;
            break;
        }
    }

    if let Some((text, usage)) = done {
        // The turn's own timing and attribution, read before the commit so the
        // reply row and the TUI's footer carry the same value. Taken from the
        // turn state rather than the clock here: a retried turn's clock starts
        // at its prompt's accept, not at this attempt's.
        let meta = {
            let mut ts = turn_state.lock().await;
            ts.finishing = true;
            ts.meta()
        };
        let duration_ms = meta.duration_ms;
        let mut guard = session.lock().await;
        let combined = {
            let worker_usage = worker_usage.lock().unwrap();
            usage + *worker_usage
        };
        // The row's request payload is the turn's last main-stream request,
        // not the run's aggregated usage (`usage`, which sums every call the
        // run made and is what `combined` — the per-row session totals —
        // wants). Restoring an aggregate as the session's usage anchor would
        // over-state the context a loaded session occupies, sometimes many
        // times over the window. A run that reported no per-call usage leaves
        // the payload empty so the reader falls back to the row's columns.
        let request_usage = main_request_usage.unwrap_or_default();
        // A continued turn fills the reply row the retry picked up instead of
        // appending a second one: the row ends up holding the whole turn, its
        // interrupted marker cleared.
        let seq = match continuation_seq {
            Some(seq) if (seq as usize) < guard.messages.len() => {
                guard.messages[seq as usize].content = text.clone();
                seq
            }
            _ => {
                guard.push_assistant(text.clone());
                (guard.messages.len() - 1) as u64
            }
        };
        let cost = catalog_provider
            .as_ref()
            .map(|p| crate::catalog::estimate_cost(p, &model, &combined))
            .unwrap_or(0.0);
        guard.add_usage(combined, cost);
        guard.record_model_use(
            attribution.model_code.as_deref(),
            attribution.scene.as_deref(),
        );
        let models_used = guard.models_used.clone();
        let usage_snapshot = guard.usage();
        let cost_snapshot = guard.cost;
        let id = guard.id;
        let reasoning = pending_reasoning.clone();
        guard.reasoning.insert(seq, reasoning.clone());
        if !text_segments.is_empty() {
            guard.text_segments.insert(seq, text_segments.clone());
        }
        if continuation_seq.is_some() {
            // The seeded calls are already on the path: replace them with the
            // attempt's full list so the row keeps one call sequence, and drop
            // the interrupted marker the cut attempt set.
            guard
                .tool_records
                .retain(|record| record.message_seq != seq);
            guard.interrupted.remove(&seq);
        }
        guard.tool_records.append(&mut turn_tool_records);
        if !meta.is_empty() {
            guard.message_meta.insert(seq, meta.clone());
        }
        let parent = guard.leaf_id;
        drop(guard);
        if let Some(id) = id {
            let _ = event_tx
                .send(Event::ModelUsed {
                    session_id: id,
                    models: models_used,
                })
                .await;
        }
        if let Some(id) = id {
            if let Some(msg_id) = assistant_message_id {
                let _ = store
                    .update_message(
                        msg_id,
                        &text,
                        &reasoning,
                        &text_segments,
                        false,
                        combined,
                        cost,
                        &request_usage,
                        &attribution,
                        duration_ms,
                    )
                    .await;
                if let Some(setup) = &embedding_setup {
                    let store_idx = store.clone();
                    let setup_idx = setup.clone();
                    let content_idx = text.clone();
                    tokio::spawn(async move {
                        let _ = embeddings::index_message(
                            &mut store_idx.clone(),
                            &setup_idx,
                            msg_id,
                            id,
                            seq,
                            &content_idx,
                        )
                        .await;
                    });
                }
            } else {
                match store
                    .append_assistant_message(
                        id,
                        parent,
                        &text,
                        &reasoning,
                        &text_segments,
                        false,
                        combined,
                        cost,
                        &request_usage,
                        &attribution,
                        duration_ms,
                    )
                    .await
                {
                    Ok(msg) => {
                        session.lock().await.leaf_id = Some(msg.id);
                        if let Some(setup) = &embedding_setup {
                            let store_idx = store.clone();
                            let setup_idx = setup.clone();
                            let content_idx = msg.content.clone();
                            tokio::spawn(async move {
                                let _ = embeddings::index_message(
                                    &mut store_idx.clone(),
                                    &setup_idx,
                                    msg.id,
                                    id,
                                    seq,
                                    &content_idx,
                                )
                                .await;
                            });
                        }
                    }
                    Err(e) => {
                        let _ = event_tx
                            .send(Event::StreamError {
                                error: format!("failed to persist message: {e}"),
                            })
                            .await;
                    }
                }
            }
        }
        let _ = event_tx.send(Event::TurnMeta { meta }).await;
        let _ = event_tx.send(Event::StreamDone { text, usage }).await;
        let _ = event_tx
            .send(Event::UsageSnapshot {
                usage: usage_snapshot,
                cost: cost_snapshot,
            })
            .await;
    }
    let _ = stream_done_tx.send(outcome).await;
}

/// Tool records whose assistant message falls in the compaction span, with
/// message indices matching the walked path slice so the transcript
/// serializer can attach them to their messages.
fn span_tool_records(
    stored: &shuvarie_db::StoredSession,
    chain_index: &std::collections::HashMap<u64, usize>,
    span: std::ops::Range<usize>,
) -> Vec<crate::tool_record::ToolRecord> {
    stored
        .tool_calls
        .iter()
        .filter(|tc| {
            chain_index
                .get(&tc.message_id)
                .is_some_and(|&idx| span.contains(&idx))
        })
        .map(|tc| {
            let mut record = crate::tool_record::ToolRecord::from_stored(tc.clone());
            if let Some(&idx) = chain_index.get(&record.message_id) {
                record.message_seq = idx as u64;
            }
            record
        })
        .collect()
}

async fn ensure_assistant_row(
    assistant_message_id: &mut Option<u64>,
    assistant_seq: &mut u64,
    session: &Arc<Mutex<Session>>,
    store: &mut Store,
    reasoning: &[shuvarie_db::ReasoningSegment],
    attribution: &shuvarie_db::Attribution,
    _event_tx: &Sender<Event>,
) {
    if assistant_message_id.is_some() {
        return;
    }
    let (id, parent) = {
        let guard = session.lock().await;
        (guard.id, guard.leaf_id)
    };
    let Some(id) = id else {
        return;
    };
    if let Ok(msg) = store
        .append_assistant_message(
            id,
            parent,
            "",
            reasoning,
            &[],
            false,
            shuvarie_llm::TokenUsage::default(),
            0.0,
            &shuvarie_llm::TokenUsage::default(),
            attribution,
            // The row is a placeholder the commit overwrites (timing and all);
            // a turn cut before it settles keeps no duration.
            None,
        )
        .await
    {
        *assistant_message_id = Some(msg.id);
        *assistant_seq = msg.seq;
        session.lock().await.leaf_id = Some(msg.id);
    }
}

fn serialize_file_change(fc: &Option<FileChange>) -> (String, Option<String>, Option<String>) {
    match fc {
        Some(change) => {
            let json = serde_json::to_string(change).unwrap_or_default();
            (json, change.original_content(), change.new_content())
        }
        None => (String::new(), None, None),
    }
}

/// The blank line a resumed attempt's first text (or reasoning) run opens
/// with: it continues the partial a connection cut, and a fresh paragraph is
/// how two runs of one turn read apart. The seam travels inside the delta, so
/// every accumulator of the turn joins the reply exactly like the store does.
fn resume_seam(delta: &str) -> String {
    if delta.starts_with('\n') {
        delta.to_string()
    } else {
        format!("\n\n{delta}")
    }
}

/// Killed records for the tool calls of an interrupted turn that never
/// returned: no output, `ok: false`, flagged killed, duration up to the cut.
fn killed_records(
    pending: &[PendingToolCall],
    subagent_transcripts: &HashMap<String, Vec<crate::tool_record::SubagentItem>>,
    message_id: u64,
    message_seq: u64,
) -> Vec<crate::tool_record::ToolRecord> {
    pending
        .iter()
        .map(|pending| crate::tool_record::ToolRecord {
            name: pending.name.clone(),
            args_json: pending.args_json.clone(),
            output: String::new(),
            stderr: String::new(),
            ok: false,
            killed: true,
            worker: None,
            message_id,
            message_seq,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: pending.started.elapsed().as_millis() as u64,
            transcript: subagent_transcripts
                .get(&pending.call_id)
                .cloned()
                .unwrap_or_default(),
        })
        .collect()
}

/// Cut the stream for a queued steered prompt or a permission denial:
/// persist the partial turn as interrupted, surface the cancellation, and
/// report `Preempted` back to the run loop so it dispatches any queued
/// prompt.
async fn cut_turn_cancelled(
    turn_state: &Arc<Mutex<TurnState>>,
    store: &mut Store,
    session: &Arc<Mutex<Session>>,
    event_tx: &Sender<Event>,
) -> StreamOutcome {
    persist_interrupted_turn(
        Some(turn_state.clone()),
        store,
        &Some(session.clone()),
        event_tx,
    )
    .await;
    let _ = event_tx.send(Event::StreamCancelled).await;
    StreamOutcome::Preempted
}

async fn persist_interrupted_turn(
    turn_state: Option<Arc<Mutex<TurnState>>>,
    store: &mut Store,
    session: &Option<Arc<Mutex<Session>>>,
    event_tx: &Sender<Event>,
) {
    let (
        text_segments,
        reasoning,
        msg_id,
        tool_records,
        pending_tools,
        subagent_transcripts,
        assistant_seq,
        continuing_seq,
        attribution,
        meta,
    ) = match turn_state {
        Some(ts_arc) => {
            let ts = ts_arc.lock().await;
            (
                ts.text_segments.clone(),
                ts.pending_reasoning.clone(),
                ts.assistant_message_id,
                ts.tool_records.clone(),
                ts.pending_tools.clone(),
                ts.subagent_transcripts.clone(),
                ts.assistant_seq,
                ts.continuing_seq,
                ts.attribution.clone(),
                ts.meta(),
            )
        }
        None => return,
    };
    let duration_ms = meta.duration_ms;
    let text = shuvarie_db::join_text_segments(&text_segments);
    // Whether this turn actually used the model: a pre-created row or
    // partial content means something streamed before the cut; an immediate
    // cancel (nothing persisted) records nothing.
    let produced = msg_id.is_some() || !text.is_empty() || !reasoning.is_empty();

    let Some(s) = session else {
        return;
    };
    let guard = s.lock().await;
    let Some(id) = guard.id else {
        return;
    };
    drop(guard);

    if let Some(msg_id) = msg_id {
        let _ = store
            .update_message(
                msg_id,
                &text,
                &reasoning,
                &text_segments,
                true,
                shuvarie_llm::TokenUsage::default(),
                0.0,
                &shuvarie_llm::TokenUsage::default(),
                &attribution,
                duration_ms,
            )
            .await;
        let killed = killed_records(&pending_tools, &subagent_transcripts, msg_id, assistant_seq);
        for (i, record) in killed.iter().enumerate() {
            let _ = store
                .append_tool_call(
                    id,
                    msg_id,
                    tool_records.len() as u64 + i as u64,
                    &record.name,
                    &record.args_json,
                    &record.output,
                    &record.stderr,
                    record.ok,
                    record.killed,
                    record.worker.as_deref(),
                    "",
                    None,
                    None,
                    record.duration_ms,
                    &crate::tool_record::encode_transcript(&record.transcript),
                )
                .await;
        }
        {
            let mut g = s.lock().await;
            // A continued attempt's reply row is already on the path: fill it
            // instead of pushing a second partial reply under it.
            let seq = match continuing_seq.filter(|&seq| (seq as usize) < g.messages.len()) {
                Some(seq) => {
                    g.messages[seq as usize].content = text.clone();
                    seq
                }
                None => {
                    g.push_assistant(text.clone());
                    (g.messages.len() - 1) as u64
                }
            };
            g.reasoning.insert(seq, reasoning);
            if !text_segments.is_empty() {
                g.text_segments.insert(seq, text_segments);
            }
            g.interrupted.insert(seq, true);
            // The continued row's calls were seeded into `tool_records` and
            // are already on the path: keep one sequence for the row.
            g.tool_records.retain(|record| record.message_seq != seq);
            g.tool_records.extend(tool_records);
            g.tool_records.extend(killed);
            if !meta.is_empty() {
                g.message_meta.insert(seq, meta.clone());
            }
        }
    } else if !text.is_empty() || !reasoning.is_empty() {
        let parent = { s.lock().await.leaf_id };
        if let Ok(msg) = store
            .append_assistant_message(
                id,
                parent,
                &text,
                &reasoning,
                &text_segments,
                true,
                shuvarie_llm::TokenUsage::default(),
                0.0,
                &shuvarie_llm::TokenUsage::default(),
                &attribution,
                duration_ms,
            )
            .await
        {
            let mut g = s.lock().await;
            g.leaf_id = Some(msg.id);
            g.push_assistant(text);
            let seq = g.messages.len() - 1;
            if !reasoning.is_empty() {
                g.reasoning.insert(seq as u64, reasoning.clone());
            }
            if !text_segments.is_empty() {
                g.text_segments.insert(seq as u64, text_segments);
            }
            g.interrupted.insert(seq as u64, true);
            if !meta.is_empty() {
                g.message_meta.insert(seq as u64, meta.clone());
            }
        }
    }
    // Only a turn that produced something (a pre-created row or partial
    // content) actually used the model; an immediate cancel records nothing.
    if produced {
        record_and_broadcast_model_use(s, &attribution, event_tx).await;
        // The turn's footer rides ahead of the terminal event, so the view's
        // in-flight turn still owns it when the cancellation commits it.
        let _ = event_tx.send(Event::TurnMeta { meta }).await;
    }
}

/// Record a turn's model attribution against the session and broadcast the
/// updated deduped list so the `/assisted-by` popup stays current. A no-op
/// for models outside the catalog (no code to record).
async fn record_and_broadcast_model_use(
    session: &Arc<Mutex<Session>>,
    attribution: &shuvarie_db::Attribution,
    event_tx: &Sender<Event>,
) {
    let (session_id, models) = {
        let mut guard = session.lock().await;
        guard.record_model_use(
            attribution.model_code.as_deref(),
            attribution.scene.as_deref(),
        );
        (guard.id, guard.models_used.clone())
    };
    if let Some(session_id) = session_id {
        let _ = event_tx.send(Event::ModelUsed { session_id, models }).await;
    }
}

/// Write the active session to a JSON file: an explicit path, a directory
/// (the default file name is joined under it), or the default file name in
/// the working directory.
async fn export_session(
    store: &mut Store,
    session_id: uuid::Uuid,
    path: Option<&std::path::Path>,
) -> shuvarie_db::Result<std::path::PathBuf> {
    let stored = store.load_session(session_id).await?;
    let mut file = shuvarie_db::SessionFile::from_stored(&stored);
    store.hydrate_attachment_blobs(&mut file).await?;
    let path = shuvarie_db::session_file::resolve_export_path(path, session_id);
    file.write_json(&path)?;
    Ok(path)
}

fn build_client(pc: &ProviderConfig, event_tx: &Sender<Event>) -> Result<ProviderClient, String> {
    let kind = crate::catalog::provider_kind(&pc.kind);
    let base_url = crate::catalog::base_url_for(&pc.kind, pc.base_url.as_deref());
    let on_device_code = device_code_handler(kind.r#type, pc.name.clone(), event_tx);
    // A pact may keep its key in an environment variable instead of the file.
    let api_key = pc.resolved_api_key();
    ProviderClient::build_with_device_code(
        kind,
        api_key.as_deref(),
        base_url.as_deref(),
        on_device_code,
    )
    .map_err(|e| e.to_string())
}

/// The device-code prompt handler for the transports rig runs the OAuth2
/// device flow on (ChatGPT, Copilot): forwards each sign-in prompt to the TUI
/// as [`Event::AuthPrompt`]. `try_send` because the callback runs deep inside
/// the streaming stack; a full event channel drops the prompt and the flow
/// simply times out later. `None` for every other transport.
pub(crate) fn device_code_handler(
    kind: selune::ProviderType,
    provider: String,
    event_tx: &Sender<Event>,
) -> Option<DeviceCodeHandler> {
    if !crate::catalog::supports_device_flow(kind) {
        return None;
    }
    let event_tx = event_tx.clone();
    Some(Arc::new(move |prompt: shuvarie_llm::DeviceCodePrompt| {
        let _ = event_tx.try_send(Event::AuthPrompt {
            provider: provider.clone(),
            verification_uri: prompt.verification_uri,
            user_code: prompt.user_code,
        });
    }))
}

/// Handle [`Command::AuthProviderLogin`]: drive sign-in for the provider to
/// completion — a cached or pasted credential resolves immediately, a missing
/// one runs the interactive device flow. An already-cached client is reused so
/// concurrent auth (e.g. a model listing that kicked the flow off) shares one
/// serialized device flow; otherwise a temporary client is built and the
/// token lands in the shared on-disk cache for later clients. The flow polls
/// for minutes while the user authorizes in a browser, so it runs off the
/// command loop and reports its outcome as [`Event::AuthSuccess`] /
/// [`Event::AuthFailed`], tagged with the provider's display name (the same
/// identifier [`Event::AuthPrompt`] carries). Unknown providers and
/// client-build failures report immediately.
async fn handle_auth_provider_login(
    name: String,
    providers: &BTreeMap<String, ProviderConfig>,
    clients: &HashMap<String, ProviderClient>,
    event_tx: &Sender<Event>,
) {
    let Some(pc) = providers.get(&name) else {
        let error = format!("unknown provider '{name}'");
        let _ = event_tx
            .send(Event::AuthFailed {
                provider: name,
                error,
            })
            .await;
        return;
    };
    let display = pc.name.clone();
    let client = match clients.get(&name) {
        Some(client) => client.clone(),
        None => match build_client(pc, event_tx) {
            Ok(client) => client,
            Err(error) => {
                let _ = event_tx
                    .send(Event::AuthFailed {
                        provider: display,
                        error,
                    })
                    .await;
                return;
            }
        },
    };
    let event_tx = event_tx.clone();
    tokio::spawn(async move {
        let outcome = match client.authorize().await {
            Ok(()) => Event::AuthSuccess {
                provider: display.clone(),
            },
            Err(e) => Event::AuthFailed {
                provider: display.clone(),
                error: e.to_string(),
            },
        };
        let _ = event_tx.send(outcome).await;
    });
}

/// Persist the partial reply a cut attempt streamed before its error, so the
/// turn's progress survives the retry wait and a reload shows it. The row is
/// marked interrupted; a retry that continues it keeps updating that same row
/// (`continuation_seq`) and clears the marker when the retry lands, so the turn
/// ends with one uninterrupted-looking reply.
///
/// The attempt's tool calls are part of that progress. Completed calls are
/// already on the row (`tool_records`); the calls that started but never
/// returned are written as killed records here. A retried model must not read a
/// turn in which a side-effecting call it made simply never happened — it would
/// re-issue it blind, and its own previous reply would silently lose a call.
#[allow(clippy::too_many_arguments)]
async fn persist_stream_error(
    assistant_message_id: Option<u64>,
    assistant_seq: u64,
    continuation_seq: Option<u64>,
    text_segments: &[shuvarie_db::TextSegment],
    pending_reasoning: &[shuvarie_db::ReasoningSegment],
    tool_records: &[crate::tool_record::ToolRecord],
    pending_tools: &[PendingToolCall],
    subagent_transcripts: &HashMap<String, Vec<SubagentItem>>,
    tool_seq: u64,
    session: &Arc<Mutex<Session>>,
    store: &mut Store,
    attribution: &shuvarie_db::Attribution,
    event_tx: &Sender<Event>,
) {
    let text = shuvarie_db::join_text_segments(text_segments);
    // A failure that produced nothing at all — no text, reasoning, completed
    // call or started call — has no row to settle.
    if text.is_empty()
        && pending_reasoning.is_empty()
        && tool_records.is_empty()
        && pending_tools.is_empty()
    {
        return;
    }
    let id = { session.lock().await.id };
    let Some(id) = id else {
        return;
    };
    // A call that never returned is persisted as killed, exactly as a user
    // cancel persists it (`persist_interrupted_turn`): a reload and the retried
    // request both continue from its result instead of losing the call.
    let killed = match assistant_message_id {
        Some(msg_id) if !pending_tools.is_empty() => {
            killed_records(pending_tools, subagent_transcripts, msg_id, assistant_seq)
        }
        _ => Vec::new(),
    };
    if let Some(msg_id) = assistant_message_id {
        let _ = store
            .update_message(
                msg_id,
                &text,
                pending_reasoning,
                text_segments,
                true,
                shuvarie_llm::TokenUsage::default(),
                0.0,
                &shuvarie_llm::TokenUsage::default(),
                attribution,
                // A stream error leaves the turn to its retry: the resumed
                // attempt records the whole turn's duration, so this partial
                // row carries none.
                None,
            )
            .await;
        for (i, record) in killed.iter().enumerate() {
            let _ = store
                .append_tool_call(
                    id,
                    msg_id,
                    tool_seq + i as u64,
                    &record.name,
                    &record.args_json,
                    &record.output,
                    &record.stderr,
                    record.ok,
                    record.killed,
                    record.worker.as_deref(),
                    "",
                    None,
                    None,
                    record.duration_ms,
                    &crate::tool_record::encode_transcript(&record.transcript),
                )
                .await;
        }
    } else if !text.is_empty() {
        let parent = { session.lock().await.leaf_id };
        if let Ok(msg) = store
            .append_assistant_message(
                id,
                parent,
                &text,
                pending_reasoning,
                text_segments,
                true,
                shuvarie_llm::TokenUsage::default(),
                0.0,
                &shuvarie_llm::TokenUsage::default(),
                attribution,
                None,
            )
            .await
        {
            session.lock().await.leaf_id = Some(msg.id);
        }
    }
    let mut g = session.lock().await;
    // A continued attempt already has its reply row on the path: update it in
    // place rather than pushing a second partial under it.
    let seq = match continuation_seq.filter(|&seq| (seq as usize) < g.messages.len()) {
        Some(seq) => {
            g.messages[seq as usize].content = text;
            seq
        }
        None => {
            g.push_assistant(text);
            (g.messages.len() - 1) as u64
        }
    };
    if !pending_reasoning.is_empty() {
        g.reasoning.insert(seq, pending_reasoning.to_vec());
    }
    if !text_segments.is_empty() {
        g.text_segments.insert(seq, text_segments.to_vec());
    }
    // The row's calls — the seeded continuation included — replace whatever
    // the in-memory path held for it, so the next request (a reload does not
    // necessarily happen: exhausted retries leave this session live) sees one
    // complete call sequence.
    g.tool_records.retain(|record| record.message_seq != seq);
    g.tool_records.extend(tool_records.iter().cloned());
    g.tool_records.extend(killed);
    g.interrupted.insert(seq, true);
    drop(g);
    record_and_broadcast_model_use(session, attribution, event_tx).await;
}

/// The one config field a command changed, replayed onto the target file's own
/// layer by [`persist`].
///
/// The core's `Config` is the whole chain merged: the workspace layers over the
/// global file, plus the built-in permission baseline (`stack_permissions`).
/// Writing that merge to a file would copy a workspace's `permissions` section
/// into the user's global config and re-stack the built-in path rules on every
/// save, so a save loads the target file by itself and applies only the change
/// the command actually made.
#[derive(Clone, Copy)]
enum ConfigEdit<'a> {
    /// No config field changed (a connections-only save).
    Unchanged,
    /// `ui.theme` was set; `None` returns to the terminal-mode default.
    UiTheme(&'a Option<String>),
    /// The `/codemode` switches were set. The numeric budgets and tool
    /// overrides are not reachable from the overlays and stay as the file has
    /// them.
    Codemode {
        enabled: shuvarie_config::CodemodeEnabled,
        mode: shuvarie_config::CodemodeMode,
        store: bool,
    },
}

impl ConfigEdit<'_> {
    fn apply(self, config: &mut Config) {
        match self {
            Self::Unchanged => {}
            Self::UiTheme(theme) => config.ui.theme = theme.clone(),
            Self::Codemode {
                enabled,
                mode,
                store,
            } => {
                config.codemode.enabled = enabled;
                config.codemode.mode = mode;
                config.codemode.store = store;
            }
        }
    }
}

/// Writes `edit` into the config file at `path`. The file is loaded on its own
/// (`Config::load_from`), never as the chain merge: the running config is a
/// merge of every layer over the built-in baseline, and a file only ever owns
/// the sections it defines. A `--config` file and the global config are the
/// same case.
fn save_config_layer(path: &Path, edit: ConfigEdit<'_>) -> shuvarie_config::Result<()> {
    let mut layer = Config::load_from(path)?;
    edit.apply(&mut layer);
    layer.save_to(path)
}

/// Reads the config chain the core is running under: the explicit `--config`
/// file when one was given, else the trusted workspace chain over the global
/// config.
fn load_core_config(
    workspace_root: &Path,
    trust: &TrustGrants,
    config_path: Option<&Path>,
) -> shuvarie_config::Result<Config> {
    match config_path {
        Some(path) => Config::load_explicit(path),
        None => Config::load_trusted(workspace_root, trust),
    }
}

/// Installs a freshly loaded config and refreshes the values the core cached
/// from it at startup.
fn apply_core_config(ctx: &mut CoreCtx, config: Config) {
    ctx.manager_turns = config.agent.effective_max_turns();
    ctx.worker_turns = config.agent.effective_worker_max_turns();
    ctx.max_output_chars = config.context.tool_output_max_chars;
    ctx.max_output_bytes = config.context.tool_output_max_bytes;
    ctx.config = config;
}

/// Builds the `/settings` overlay's view of the config: each layer read on its
/// own, the merged config, the paths, and whether the local layer may be
/// written.
fn build_settings_snapshot(
    effective: &Config,
    workspace_root: &Path,
    trust: &TrustGrants,
    config_path: Option<&Path>,
) -> shuvarie_config::Result<SettingsSnapshot> {
    let explicit_config = config_path.is_some();
    let global_path = Config::global_config_path(config_path)?;
    let local_path = Config::local_config_path(workspace_root);
    let global = Config::load_from(&global_path)?;
    let local = if explicit_config {
        Config::default()
    } else {
        Config::load_from(&local_path)?
    };
    let (local_writable, local_readonly_reason) = if explicit_config {
        (
            false,
            Some("an explicit --config file is the only config layer".to_string()),
        )
    } else if !trust.allows(Category::Configs) {
        (
            false,
            Some("this workspace's config files are not trusted".to_string()),
        )
    } else {
        (true, None)
    };
    Ok(SettingsSnapshot {
        global,
        local,
        effective: effective.clone(),
        global_path,
        local_path,
        local_writable,
        local_readonly_reason,
        explicit_config,
    })
}

/// Applies staged settings edits to one layer's own file. The layer is loaded
/// by itself (never the merged chain), edited, and saved, so untouched fields
/// keep exactly what the file already says.
fn apply_settings_edits(
    config_path: Option<&Path>,
    workspace_root: &Path,
    trust: &TrustGrants,
    scope: SettingsScope,
    edits: &[SettingEdit],
) -> shuvarie_config::Result<()> {
    let path = match scope {
        SettingsScope::Global => Config::global_config_path(config_path)?,
        SettingsScope::Local => {
            if config_path.is_some() {
                return Err(shuvarie_config::ConfigError::Setting(
                    "an explicit --config file replaces the local config layer".to_string(),
                ));
            }
            if !trust.allows(Category::Configs) {
                return Err(shuvarie_config::ConfigError::Setting(
                    "this workspace's config files are not trusted".to_string(),
                ));
            }
            Config::local_config_path(workspace_root)
        }
    };
    let mut layer = Config::load_from(&path)?;
    for edit in edits {
        match &edit.value {
            Some(value) => edit.id.set(&mut layer, value)?,
            None => edit.id.reset(&mut layer),
        }
    }
    layer.save_to(&path)
}

async fn persist(
    config_edit: ConfigEdit<'_>,
    connections: &Connections,
    config_path: Option<&Path>,
    connections_path: Option<&Path>,
    event_tx: &Sender<Event>,
) {
    let config_result = match config_path {
        Some(path) => save_config_layer(path, config_edit),
        None => match Config::config_path() {
            Ok(path) => save_config_layer(&path, config_edit),
            Err(e) => Err(e),
        },
    };
    let connections_result = match connections_path {
        Some(path) => connections.save_to(path),
        None => connections.save(),
    };
    match (config_result, connections_result) {
        (Ok(()), Ok(())) => {
            let _ = event_tx.send(Event::ConfigSaved).await;
        }
        (Err(e), _) | (_, Err(e)) => {
            let _ = event_tx
                .send(Event::ConfigError {
                    error: e.to_string(),
                })
                .await;
        }
    }
}

/// The configured per-result character cap in tokens, by the chars/4
/// heuristic both this crate and rig count with. `0` disables the cap, which
/// rig's budget spells as "no result is stubbed for size".
fn tool_result_tokens(chars: usize) -> u64 {
    if chars == 0 {
        u64::MAX
    } else {
        (chars / 4) as u64
    }
}

/// Build a context budget for the active model from the catalog's known
/// context length (or the config's fallback) and the `[context]` settings.
/// Returns `None` when context management is disabled.
///
/// Both sizes follow the model's window: the reserve is the one the window
/// affords (a configured `reserved` replaces it), and the tail is a share of
/// the window up to a cap (a configured `keep-recent-tokens` is held to that
/// cap). A fixed twenty thousand tokens is most of a sixty-five-thousand-token
/// window and a rounding error on a six-hundred-thousand-token one.
fn context_budget(
    config: &Config,
    provider: Option<&selune::Provider>,
    model: &str,
) -> Option<shuvarie_llm::ContextBudget> {
    if config.context.disabled {
        return None;
    }
    let known = catalog_window(provider, model);
    let window = known.unwrap_or(config.context.fallback_context_length);
    let reserved = match config.context.reserved {
        0 => shuvarie_llm::reserve(window, 0),
        reserved => reserved,
    };
    Some(
        shuvarie_llm::ContextBudget::new(window)
            // Only a catalog window is a fact. The fallback bounds the request
            // for trimming, but a guessed window must not drive the measured
            // compaction stop for a custom model.
            .with_trigger_window(known.unwrap_or(0))
            .reserved(reserved)
            .tail(shuvarie_llm::tail_budget(
                window,
                config.context.keep_recent_tokens,
            ))
            .per_result(tool_result_tokens(config.context.tool_output_max_chars))
            // Pruning is this crate's reclaiming layer, so a request trimmed below
            // the window never silently becomes a fragment of the conversation the
            // store holds: the run stops and the caller compacts instead.
            .allow_drop(false)
            .prune(config.context.prune_tool_results),
    )
}

/// The catalog's context window for `model`, when the catalog lists it with a
/// usable (positive) window.
fn catalog_window(provider: Option<&selune::Provider>, model: &str) -> Option<u64> {
    provider
        .and_then(|p| crate::catalog::context_length(p, model))
        .map(|n| n.max(0) as u64)
        .filter(|&n| n > 0)
}

/// The `[context]` limits one compaction runs under for `model`, and where it
/// keeps what it replaces.
///
/// The spill directory comes from the config so a test that compacts does not
/// write into a real user's data directory; unset means the platform data
/// directory.
fn compaction_settings(
    config: &Config,
    provider: Option<&selune::Provider>,
    model: &str,
) -> crate::compaction::CompactionSettings {
    // Compaction is sized from the model's window only when the catalog knows
    // it; an unknown model keeps `0` so the unknown-window defaults apply
    // instead of a guess that could keep too much or too little.
    let window = catalog_window(provider, model).unwrap_or(0);
    let limits = crate::compaction::CompactionLimits {
        keep_recent_tokens: shuvarie_llm::tail_budget(window, config.context.keep_recent_tokens),
        window,
    };
    match &config.context.transcript_dir {
        Some(dir) => crate::compaction::CompactionSettings::data_dir(limits)
            .with_transcripts(Some(std::path::PathBuf::from(dir))),
        None => crate::compaction::CompactionSettings::data_dir(limits),
    }
}

/// The catalog provider an active connection resolves to: the connection is
/// keyed by its own id, so the lookup goes through its `catalog` field rather
/// than the connection key.
fn active_catalog_provider<'a>(
    connections: &Connections,
    providers: &'a [selune::Provider],
) -> Option<&'a selune::Provider> {
    let active = connections.active.as_ref()?;
    let id = connections.providers.get(&active.provider)?.catalog_id()?;
    crate::catalog::find_provider(providers, id)
}

/// [`compaction_settings`] for the active connection, resolved through the catalog.
fn active_compaction_settings(ctx: &CoreCtx) -> crate::compaction::CompactionSettings {
    let providers = crate::catalog::providers();
    let provider = active_catalog_provider(&ctx.connections, &providers);
    let model = ctx
        .connections
        .active
        .as_ref()
        .and_then(|active| active.model.as_deref())
        .unwrap_or_default();
    compaction_settings(&ctx.config, provider, model)
}
