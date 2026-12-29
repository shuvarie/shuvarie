use super::*;

impl CoreCtx {
    /// The turn's codemode wiring, or `None` when the feature is off (the
    /// default). The roster itself is not decided here -- `all_tools` has just
    /// built it, and the scriptable part of it is exactly what
    /// [`crate::tools::codemode::install`] takes.
    pub(super) fn codemode_wiring(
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
    pub(super) fn codemode_wiring_with_store(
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

    pub(super) async fn side_question_error(&self, id: u64, error: String) {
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
    pub(super) async fn start_side_question(&mut self, id: u64, question: String) {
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
        let provider_name = &active.provider;
        let Some(ref model) = active.model else {
            self.side_question_error(id, "no active model".into()).await;
            return;
        };
        let client = match client_for(
            &mut self.clients,
            &mut self.connections,
            &self.event_tx,
            provider_name,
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
        let agents_md = crate::context::load_agents_md(&self.project_root, &self.trust);
        let agents_budget = agents_md.remaining_budget();
        let loaded_context = agents_md.merged(crate::context::load_context_dir(
            &self.project_root,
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
            .get(provider_name)
            .and_then(|pc| pc.catalog_id())
            .and_then(|id| crate::catalog::find_provider(&providers, id))
            .cloned();
        let catalog_model = catalog_provider
            .as_ref()
            .and_then(|p| crate::catalog::find_model(p, model));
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
            // A side question is a one-shot answer: goal mode's stop hook and
            // the `goal` tool belong to the main conversation only.
            false,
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
            None,
            codemode,
        );
        if let Err(error) = crate::attachments::prepare_for_send(
            &mut prior,
            &[],
            model,
            accepts_tool_images,
            &settings,
        ) {
            self.side_question_error(id, error).await;
            return;
        }
        let blobs = crate::attachments::collect_blobs(&mut self.store, &prior, &[]).await;
        let prior = crate::scenes::inject_history(&scene, &prior, Some(&question), false);
        let budget = context_budget(&self.config, catalog_provider.as_ref(), model)
            .map(|b| b.preamble(shuvarie_llm::estimate_text_tokens(&preamble)));
        // Subagents run on `active`'s `subagent-model` when one is configured,
        // else on this turn's model.
        let subagent_model = active.subagent_model_or(model);
        let subagent_budget = subagent_budget(
            &self.config,
            catalog_provider.as_ref(),
            budget,
            model,
            &subagent_model,
        );
        let crate::agents::SubagentSet { subagent, usage: _ } = crate::agents::build_subagent(
            client.clone(),
            &subagent_model,
            self.lsp.clone(),
            file_locks,
            progress,
            self.worker_turns,
            self.max_output_chars,
            self.max_output_bytes,
            subagent_budget,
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
                model,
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
    pub(super) async fn start_user_turn(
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
                    .create_session_with_worktree(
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
                        self.worktree.as_deref(),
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
            // Keep the session's recorded worktree in step with where this
            // core actually runs (a resume may have fallen back to main).
            if let Err(e) = self.store.set_worktree(id, self.worktree.as_deref()).await {
                let _ = self
                    .event_tx
                    .send(Event::StreamError {
                        error: format!("failed to record the session's worktree: {e}"),
                    })
                    .await;
            }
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
    pub(super) async fn self_replay_send(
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
        let agents_md = crate::context::load_agents_md(&self.project_root, &self.trust);
        let agents_budget = agents_md.remaining_budget();
        let loaded_context = agents_md.merged(crate::context::load_context_dir(
            &self.project_root,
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
        // Goal mode: an active `/goal` adds the goal-mode preamble note and
        // offers the `goal` tool, the only way the agent closes the goal
        // (which is what lets the stop hook stop continuing after the turn).
        let goal_tool = self.goal_tool_context();
        let base = preamble_notes(
            base,
            web_search.is_some(),
            !scene
                .subagents()
                .is_some_and(|subagents| subagents.disabled),
            self.headless,
            goal_tool.is_some(),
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
            goal_tool,
            codemode,
        );
        // The turn's attribution: the resolved model's assisted-by code — the
        // catalog's model code when the model is known, else its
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
        // Subagents run on `active`'s `subagent-model` when one is configured,
        // else on this turn's model.
        let subagent_model = self
            .connections
            .active
            .as_ref()
            .map(|active| active.subagent_model_or(&model).to_string())
            .unwrap_or_else(|| model.clone());
        let subagent_budget = subagent_budget(
            &self.config,
            catalog_provider.as_ref(),
            budget,
            &model,
            &subagent_model,
        );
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
            &subagent_model,
            self.lsp.clone(),
            file_locks,
            progress,
            self.worker_turns,
            self.max_output_chars,
            self.max_output_bytes,
            subagent_budget,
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
    pub(super) async fn resume_last_turn(&mut self, mode: ResumeMode) {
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
