use super::*;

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
pub(super) async fn switch_scene(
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

pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(super) async fn release_active_lock(ctx: &mut CoreCtx) {
    if let Some(id) = ctx.locked_session.take() {
        let _ = ctx.store.release_session_lock(id).await;
    }
}

pub(super) const SEARCH_LIMIT: u64 = 50;

pub(super) async fn emit_lsp_status(mgr: &shuvarie_lsp::LspManager, event_tx: &Sender<Event>) {
    let _ = event_tx
        .send(Event::LspStatus {
            servers: mgr.status_snapshot(),
        })
        .await;
}

pub(super) async fn emit_mcp_status(mgr: &shuvarie_mcp::McpManager, event_tx: &Sender<Event>) {
    let _ = event_tx
        .send(Event::McpStatus {
            servers: mgr.status_snapshot(),
        })
        .await;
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
pub(super) fn spawn_title_draft(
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

/// Resolve a custom command's `model` spec (`<provider_kind>/<model>`) to the
/// provider connection id + model id to stream on. The provider entry comes
/// from the `default-providers` config: the last `use` entry whose connection
/// still exists and whose `kind` resolves to the requested type wins; with no
/// matching entry, the first configured provider of that type (lowest id) is
/// used. A failed resolution reports the reason as an error.
pub(super) fn resolve_model_override(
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

pub(super) async fn load_startup_session(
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

pub(super) async fn stream_busy(
    active_stream: &Option<AbortHandle>,
    event_tx: &Sender<Event>,
) -> bool {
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
pub(super) async fn stop_side_question(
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
pub(super) async fn stop_all_side_questions(ctx: &mut CoreCtx) {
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
pub(super) async fn cut_running_stream(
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
pub(super) type SteeredPrompt = (String, Vec<crate::attachments::Prepared>, Option<String>);

pub(super) async fn clear_steered(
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
pub(super) fn dismiss_pending_questions(
    pending_questions: &mut HashMap<u64, oneshot::Sender<AnswerResponse>>,
) {
    pending_questions.clear();
}

/// Settle all pending permission asks as denied (dropping the responder makes
/// the awaiting tool error out with a user-denied message).
pub(super) fn dismiss_pending_permissions(
    pending_permissions: &mut HashMap<u64, PendingPermission>,
) {
    pending_permissions.clear();
}

/// Settle all pending GPG passphrase prompts as cancelled (dropping the
/// responder makes the terminal driver interrupt its command).
pub(super) fn dismiss_pending_passphrases(
    pending_passphrases: &mut HashMap<u64, PendingPassphrase>,
) {
    pending_passphrases.clear();
}

pub(super) fn client_for<'a>(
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
