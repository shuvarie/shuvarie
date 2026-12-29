use super::*;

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
    cmd_rx: Receiver<Command>,
    event_tx: Sender<Event>,
) {
    // The single-root case: the project root is the workspace the permission
    // rules were compiled for, and there is no worktree to record.
    let project_root = permissions.workspace_root().to_path_buf();
    run_inner(
        project_root,
        None,
        config,
        connections,
        store,
        startup,
        config_path,
        connections_path,
        permissions,
        trust,
        scene_set,
        cmd_rx,
        event_tx,
    )
    .await
}

/// [`run`] with the project root separated from the agent's root (a linked
/// worktree when the core runs in one) plus the worktree name sessions
/// record. The permission rules are compiled against the agent's root; the
/// config chain, trust, store, skills, context files, and attachments stay
/// anchored to the project root.
#[allow(clippy::too_many_arguments)]
pub async fn run_in(
    project_root: PathBuf,
    worktree: Option<String>,
    config: Config,
    connections: Connections,
    store: Store,
    startup: StartupSession,
    config_path: Option<PathBuf>,
    connections_path: Option<PathBuf>,
    permissions: Arc<crate::permissions::Permissions>,
    trust: TrustGrants,
    scene_set: shuvarie_config::SceneSet,
    cmd_rx: Receiver<Command>,
    event_tx: Sender<Event>,
) {
    run_inner(
        project_root,
        worktree,
        config,
        connections,
        store,
        startup,
        config_path,
        connections_path,
        permissions,
        trust,
        scene_set,
        cmd_rx,
        event_tx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    project_root: PathBuf,
    worktree: Option<String>,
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
    // The in-flight history search. Each new `SearchHistory` query aborts the
    // previous task, so only the query the user pauses on actually hits the
    // store (typing a word issues one command per keystroke).
    let mut search_task: Option<AbortHandle> = None;
    const SEARCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(180);
    const SEMANTIC_SEARCH_DELAY: std::time::Duration = std::time::Duration::from_millis(300);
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

    let skills = crate::skills::Skills::load(&project_root, &config.skills, &trust)
        .with_builtins(config.codemode.is_possible());
    let _ = event_tx
        .send(Event::SkillsLoaded {
            skills: skills.skills.clone(),
            warnings: skills.warnings.clone(),
        })
        .await;

    let custom_commands = crate::custom_commands::CustomCommands::load(&project_root);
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
        project_root,
        workspace_root,
        worktree,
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
        goal: crate::goal::SharedGoal::new(),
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
                                    subagent_model: None,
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
                            &ctx.project_root,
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
                            &ctx.project_root,
                            &ctx.trust,
                            scope,
                            &edits,
                        );
                        let outcome = saved.and_then(|()| {
                            let config = load_core_config(
                                &ctx.project_root,
                                &ctx.trust,
                                config_path.as_deref(),
                            )?;
                            apply_core_config(&mut ctx, config);
                            build_settings_snapshot(
                                &ctx.config,
                                &ctx.project_root,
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
                            &ctx.project_root,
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
                        ctx.clear_goal().await;
                    }
                    Command::SendMessage {
                        content,
                        attachments,
                        model,
                    } => {
                        let attachments = match
                            crate::attachments::resolve_attachments(
                                &ctx.project_root,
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
                    Command::SetGoal { objective } => {
                        let objective = objective.trim().to_string();
                        if objective.is_empty() {
                            let _ = ctx
                                .event_tx
                                .send(Event::StreamError {
                                    error: "usage: /goal <objective>".into(),
                                })
                                .await;
                            continue;
                        }
                        // The goal is recorded before the turn starts: the
                        // goal-mode preamble and the `goal` tool must be on
                        // the turn's very first request. Starting one cancels
                        // whichever goal was active before.
                        let content = ctx.start_goal(&objective).await;
                        if is_busy(&ctx, pending_retry.as_ref()) {
                            steered.push((content.clone(), Vec::new(), None));
                            ctx.steer.arm();
                            let _ = ctx.event_tx.send(Event::PromptSteered { content }).await;
                            continue;
                        }
                        overflow_retries = 0;
                        pending_retry = None;
                        turn_retries = 0;
                        ctx.active_stream = None;
                        ctx.start_user_turn(content, Vec::new(), false, None).await;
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
                                    &ctx.project_root,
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
                            &ctx.project_root,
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
                                &ctx.project_root,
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
                            crate::attachments::directory_candidates(&ctx.project_root, &path);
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
                                ctx.clear_goal().await;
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
                        if let Some(handle) = search_task.take() {
                            handle.abort();
                        }
                        let query = query.trim().to_string();
                        if query.is_empty() {
                            let _ = ctx.event_tx.send(Event::SearchResults { hits: vec![] }).await;
                            continue;
                        }
                        let mut store = ctx.store.clone();
                        let tx = ctx.event_tx.clone();
                        let setup = ctx.embedding_setup.clone();
                        search_task = Some(
                            tokio::spawn(async move {
                                // Debounce the keystroke burst: a newer query
                                // aborts this task while it sleeps, so the
                                // store is scanned once the typing settles.
                                tokio::time::sleep(SEARCH_DEBOUNCE).await;
                                let fts_hits = match store.search_messages(&query, SEARCH_LIMIT).await
                                {
                                    Ok(hits) => hits,
                                    Err(e) => {
                                        let _ = tx
                                            .send(Event::SearchError {
                                                error: e.to_string(),
                                            })
                                            .await;
                                        return;
                                    }
                                };
                                let Some(setup) = setup else {
                                    let _ = tx.send(Event::SearchResults { hits: fts_hits }).await;
                                    return;
                                };
                                // Show the full-text hits right away, then fold
                                // in the semantic ones once the embedding call
                                // has had its own short beat to land.
                                let _ = tx
                                    .send(Event::SearchResults {
                                        hits: fts_hits.clone(),
                                    })
                                    .await;
                                tokio::time::sleep(SEMANTIC_SEARCH_DELAY).await;
                                let texts = vec![query];
                                let vecs = setup
                                    .client
                                    .embed(&setup.model, setup.dims, &texts)
                                    .await;
                                let Ok(mut vecs) = vecs else { return };
                                let Some(vec) = vecs.pop() else { return };
                                let Ok(semantic_hits) =
                                    store.semantic_search(vec, SEARCH_LIMIT).await
                                else {
                                    return;
                                };
                                let merged = embeddings::rrf_merge(
                                    fts_hits,
                                    semantic_hits,
                                    60,
                                    SEARCH_LIMIT as usize,
                                );
                                let _ = tx.send(Event::SearchResults { hits: merged }).await;
                            })
                            .abort_handle(),
                        );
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
                        // A fork rewinds the conversation: the goal it was
                        // pursuing no longer describes what the model sees, so
                        // goal mode ends with the path it was working on.
                        ctx.clear_goal().await;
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
                            &ctx.project_root,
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
                            crate::custom_commands::CustomCommands::load(&ctx.project_root);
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
                    finished @ (StreamOutcome::Finished
                    | StreamOutcome::Preempted
                    | StreamOutcome::Cancelled) => {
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
                            // Goal mode's stop hook: a turn that ended normally
                            // while a `/goal` is still active does not end the
                            // work — the reminder turn starts right away. A
                            // user cancel or a steer cut leaves an active goal
                            // idle instead: the agent is only continued after
                            // a turn of its own (or a new `/goal`).
                            if matches!(finished, StreamOutcome::Finished)
                                && let Some(reminder) = ctx.goal_stop_hook().await
                            {
                                ctx.start_user_turn(reminder, Vec::new(), false, None).await;
                            }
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
