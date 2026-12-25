use super::*;

/// Embed `texts` through a rig embedding model, converting to `f32` vectors.
pub(super) async fn embed_via(
    model: DynModel<Embedding>,
    texts: Vec<String>,
) -> Result<Vec<Vec<f32>>> {
    use riglite::embeddings::EmbeddingsBuilder;

    let embeddings = EmbeddingsBuilder::new(model)
        .documents(texts.to_vec())
        .map_err(|e| LlmError::Embedding(e.to_string()))?
        .build()
        .await
        .map_err(|e| LlmError::Embedding(e.to_string()))?;
    Ok(embeddings
        .into_iter()
        .flat_map(|(_, embeddings)| embeddings)
        .map(|embedding| embedding.vec.iter().map(|&v| v as f32).collect())
        .collect())
}

/// Run a worker-agent request against an erased completion model.
pub(super) async fn worker_via(
    model: DynModel<Completion>,
    req: &crate::agent::WorkerRequest,
) -> std::result::Result<String, String> {
    let user_msg = riglite::message::Message::user(req.task.clone());
    let activity_tx = req.activity_tx.clone();
    let usage = std::sync::Arc::clone(&req.usage);
    let file_hook =
        FileChangeHook::new().with_early_finish(Some(req.parent.clone()), activity_tx.clone());
    let agent = agent_with_tools(
        model,
        Some(&req.preamble),
        req.tools.clone(),
        req.context_budget,
        None,
        file_hook.clone(),
        None,
        req.max_tokens,
    );
    run_worker_agent(
        agent,
        &req.parent,
        user_msg,
        activity_tx,
        usage,
        req.max_turns,
        req.max_tokens,
        file_hook,
    )
    .await
}

/// Stream a chat turn through an erased completion model.
#[allow(clippy::too_many_arguments)]
pub(super) async fn stream_via(
    model: DynModel<Completion>,
    preamble: Option<&str>,
    dynamic: Vec<DynamicTool>,
    context_budget: Option<crate::ContextBudget>,
    seed_usage: Option<crate::TokenUsage>,
    file_hook: FileChangeHook,
    user_msg: riglite::message::Message,
    rig_history: Vec<riglite::message::Message>,
    receivers: Vec<tokio::sync::mpsc::Receiver<StreamItem>>,
    has_subagent: bool,
    spec: riglite::agent::run::RunSpec,
    tool_concurrency: usize,
    control: FlowControl,
) -> StreamStream {
    let agent = agent_with_tools(
        model,
        preamble,
        dynamic,
        context_budget,
        seed_usage,
        file_hook.clone(),
        Some(control.clone()),
        spec.max_tokens,
    );
    // `tool_concurrency` caps how many tools run at once within an assistant
    // message — a batch of worker briefs in an orchestration scene spawns in
    // parallel, and the scene default is parallel too; a scene may still set
    // `1` for a sequential batch. Streamed output ordering is preserved either
    // way. rig announces every call of the batch
    // before any of them runs, so the calls past the limit start only as earlier
    // ones settle: the core tells the two apart (its `ToolGate`) to show the
    // queued blocks as waiting rather than spinning them all.
    let runner = agent
        .prompt(user_msg)
        .history(rig_history)
        .spec(spec)
        .tool_concurrency(tool_concurrency);
    // The preamble is this crate's own text and outranks whatever the spec
    // carried, so it is applied after it.
    let runner = match preamble {
        Some(preamble) => runner.preamble(preamble),
        None => runner.without_preamble(),
    };
    let stream = runner
        // The control outlives this run, so the run adopts its handle: the
        // phase the control reports is then rig's own.
        .with_cancel(control.handle())
        .stream();
    map_agent_stream(stream, receivers, has_subagent, file_hook)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn agent_with_tools(
    model: DynModel<Completion>,
    preamble: Option<&str>,
    dynamic: Vec<DynamicTool>,
    context_budget: Option<crate::ContextBudget>,
    seed_usage: Option<crate::TokenUsage>,
    file_hook: FileChangeHook,
    control: Option<FlowControl>,
    // The completion this run asks for, when the caller set one: the compaction
    // trigger keeps room for it, because a provider refuses a request whose
    // prompt plus `max_tokens` exceeds the window.
    max_output_tokens: Option<u64>,
) -> riglite::agent::Agent {
    let builder = riglite::agent::AgentBuilder::new(model);
    let builder = match preamble {
        Some(p) => builder.preamble(p),
        None => builder.without_preamble(),
    };
    let builder = builder.dynamic_tools(dynamic);
    // rig trims a request to fit and stops one nothing can trim. The hook here
    // adds this crate's two policies: the compaction trigger, which needs a
    // summarizer only this crate has, and the cap on one tool result, which
    // rig's trim leaves alone inside the tail.
    let builder = match context_budget {
        Some(budget) => {
            // A seeded conversation is judged by what its last request really
            // read rather than a chars/4 guess; a fresh one starts unanchored.
            let seeded = match seed_usage {
                Some(seed) => {
                    riglite::context::ContextHook::new(budget.inner()).anchored_from(seed)
                }
                None => riglite::context::ContextHook::new(budget.inner()),
            };
            // The per-result cap is this crate's own: rig stubs an old result
            // past the tail, and a fresh oversized one lands whole.
            let cap = result_cap(&budget.inner());
            // The trigger trusts only a window the catalog actually knows; a
            // fallback guess sizes the request budget but must not stop a
            // custom model for compaction.
            let trigger_window = budget.trigger_window();
            let policy = match seed_usage {
                Some(seed) => {
                    crate::CompactionHook::new(trigger_window, budget.reserved_tokens(), cap)
                        .seeded(seed, trigger_window)
                }
                None => crate::CompactionHook::new(trigger_window, budget.reserved_tokens(), cap),
            };
            let policy = match max_output_tokens {
                Some(tokens) => policy.with_max_output_tokens(tokens),
                None => policy,
            };
            builder.add_hook(seeded).add_hook(policy)
        }
        None => builder,
    };
    let builder = builder.add_hook(file_hook);
    let builder = match control {
        Some(control) => builder.add_hook(LedgerHook::new(control)),
        None => builder,
    };
    builder.build()
}

/// The most characters of one tool result a budget allows: the same limit rig
/// trims old results to, counted in tokens at the chars/4 heuristic this crate
/// and rig both use, so one `[context] tool_output_max_chars` drives both.
/// Rig spells "no per-result limit" as `u64::MAX`; this crate spells it as a
/// `0` cap.
pub(super) fn result_cap(budget: &riglite::context::Budget) -> usize {
    match budget.per_result_tokens() {
        u64::MAX => 0,
        tokens => usize::try_from(tokens.saturating_mul(4)).unwrap_or(usize::MAX),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_worker_agent(
    agent: riglite::agent::Agent,
    parent: &str,
    prompt: riglite::message::Message,
    activity_tx: tokio::sync::mpsc::Sender<StreamItem>,
    usage: std::sync::Arc<std::sync::Mutex<crate::TokenUsage>>,
    max_turns: usize,
    // The completion the request asks for, when the caller set one: a
    // summarizer caps its own output so a nearly full session is not refused
    // for being too long, which is the failure compaction exists to prevent.
    max_tokens: Option<u64>,
    file_hook: FileChangeHook,
) -> std::result::Result<String, String> {
    let runner = agent.prompt(prompt).max_turns(max_turns);
    let runner = match max_tokens {
        Some(tokens) => runner.max_tokens(tokens),
        None => runner,
    };
    let mut stream = runner.stream();

    let parent = Some(parent.to_string());
    let mut turn_text = TurnText::default();
    let mut usage_aggregate = crate::TokenUsage::default();
    let mut tool_names: std::collections::HashMap<CallId, String> =
        std::collections::HashMap::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(riglite::agent::RunEvent::Text { text, .. }) => {
                // The inner reply streams out too: the drawer shows the
                // subagent's own conversation as it happens.
                let delta = turn_text.push(text);
                let _ = activity_tx
                    .send(StreamItem::Delta {
                        text: delta,
                        parent: parent.clone(),
                    })
                    .await;
            }
            Ok(riglite::agent::RunEvent::Reasoning { text, .. }) if !text.is_empty() => {
                let _ = activity_tx
                    .send(StreamItem::Reasoning {
                        text,
                        parent: parent.clone(),
                    })
                    .await;
            }
            Ok(riglite::agent::RunEvent::ToolCall { tool_call }) => {
                tool_names.insert(tool_call.id.clone(), tool_call.function.name.to_string());
                let _ = activity_tx
                    .send(StreamItem::ToolStart {
                        name: tool_call.function.name.to_string(),
                        args: tool_call.function.arguments_value(),
                        parent: parent.clone(),
                        call_id: tool_call.id.to_string(),
                    })
                    .await;
            }
            Ok(riglite::agent::RunEvent::ToolResult { tool_result })
                if !file_hook.surfaced_early(&tool_result.call) =>
            {
                let call_id = tool_result.call.clone();
                let tool_name = tool_names.remove(&call_id).unwrap_or_default();
                let captured = file_hook.take(&call_id);
                let mut output = String::new();
                for content in tool_result.content.iter() {
                    if let Some(text) = content.as_text() {
                        if !output.is_empty() {
                            output.push('\n');
                        }
                        output.push_str(text);
                    }
                }
                let mut ok = !captured.failed;
                if output.is_empty() {
                    ok = false;
                    output = String::from("(no output)");
                }
                let _ = activity_tx
                    .send(StreamItem::ToolResult {
                        name: tool_name,
                        output,
                        ok,
                        parent: parent.clone(),
                        file_change: captured.file_change,
                        streams: captured.shell,
                        call_id: call_id.to_string(),
                    })
                    .await;
            }
            Ok(riglite::agent::RunEvent::Usage(call)) => {
                let _ = activity_tx
                    .send(StreamItem::Usage {
                        usage: call.usage,
                        parent: parent.clone(),
                    })
                    .await;
            }
            Ok(riglite::agent::RunEvent::Done(resp)) => {
                usage_aggregate = resp.usage;
            }
            Ok(_) => {}
            Err(e) => {
                // `parent` is the run's label: a subagent's spawning call id, or
                // a helper completion's tag (`title`, `compaction`, …).
                let message = format!("{} failed: {e}", parent.as_deref().unwrap_or_default());
                let _ = activity_tx
                    .send(StreamItem::Error {
                        message: message.clone(),
                        reason: "Subagent failed".to_string(),
                    })
                    .await;
                return Err(message);
            }
        }
    }
    {
        let mut guard = usage.lock().unwrap();
        *guard += usage_aggregate;
    }
    Ok(turn_text.take())
}

/// Map rig's agent stream onto shuvarie's `StreamItem`s, merging in the
/// worker-activity receivers. The `file_hook`'s early-finish channel, when
/// wired, surfaces each tool result the moment its call completes; the
/// buffered rig results of those calls are dropped here.
pub(super) fn map_agent_stream(
    stream: riglite::agent::StreamingResult,
    receivers: Vec<tokio::sync::mpsc::Receiver<StreamItem>>,
    has_subagent: bool,
    file_hook: FileChangeHook,
) -> StreamStream {
    let mut tool_called = false;
    let mut turn_text = TurnText::default();
    let mut tool_names: std::collections::HashMap<CallId, String> =
        std::collections::HashMap::new();
    let main = stream.map(move |item| match item {
        Ok(riglite::agent::RunEvent::Text { text, .. }) => Some(StreamItem::Delta {
            text: turn_text.push(text),
            parent: None,
        }),
        Ok(riglite::agent::RunEvent::Reasoning { text, .. }) if !text.is_empty() => {
            Some(StreamItem::Reasoning { text, parent: None })
        }
        Ok(riglite::agent::RunEvent::ToolCall { tool_call }) => {
            tool_called = true;
            turn_text.tool_called();
            let name = tool_call.function.name.to_string();
            let call_id = tool_call.id.clone();
            tool_names.insert(call_id.clone(), name.clone());
            if has_subagent && name == crate::agent::SUBAGENT_TOOL_NAME {
                let args = tool_call.function.arguments_value();
                let text_arg = |key: &str| {
                    args.get(key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_string()
                };
                Some(StreamItem::SubagentStart {
                    title: text_arg("title"),
                    instruction: text_arg("instruction"),
                    call_id: call_id.to_string(),
                })
            } else {
                Some(StreamItem::ToolStart {
                    name,
                    args: tool_call.function.arguments_value(),
                    parent: None,
                    call_id: call_id.to_string(),
                })
            }
        }
        Ok(riglite::agent::RunEvent::ToolResult { tool_result })
            if file_hook.surfaced_early(&tool_result.call) =>
        {
            None
        }
        Ok(riglite::agent::RunEvent::ToolResult { tool_result }) => {
            let call_id = tool_result.call.clone();
            let mut output = String::new();
            for content in tool_result.content.iter() {
                if let Some(text) = content.as_text() {
                    if !output.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(text);
                }
            }
            let captured = file_hook.take(&call_id);
            let mut ok = !captured.failed;
            if output.is_empty() {
                ok = false;
                output = String::from("(no output)");
            }
            let name = tool_names.remove(&call_id).unwrap_or_default();
            Some(StreamItem::ToolResult {
                name,
                output,
                ok,
                parent: None,
                file_change: captured.file_change,
                streams: captured.shell,
                call_id: call_id.to_string(),
            })
        }
        Ok(riglite::agent::RunEvent::Done(resp)) => {
            let text = if turn_text.is_empty() && tool_called {
                String::new()
            } else {
                turn_text.take()
            };
            Some(StreamItem::Done {
                text,
                usage: resp.usage,
            })
        }
        Ok(riglite::agent::RunEvent::Usage(call)) => Some(StreamItem::Usage {
            usage: call.usage,
            parent: None,
        }),
        // Argument fragments, part boundaries, retried turns and provider
        // payloads the bridge does not model have no consumer here, and a
        // result the early-finish hook already surfaced is delivered on its
        // own channel. Dropping them costs the core's loop nothing, where an
        // empty delta would be polled, matched and ignored.
        Ok(_) => None,
        Err(e) => {
            // A stopped run is a normal end, not a retryable provider failure:
            // report it as its own item so the core persists the partial turn
            // instead of scheduling a retry. rig returns `Interrupted` when its
            // cancel handle was honored at a step boundary and `Cancelled` when
            // a hook stopped the run mid-stream; the kind says which stop it
            // was, so nothing here reads the reason's prose.
            match &e {
                // The measured trigger: the hook stopped before the call. The
                // core compacts and continues.
                riglite::agent::completion::PromptError::Cancelled {
                    kind: riglite::error::ErrorKind::ContextOverflow,
                    ..
                } => Some(StreamItem::Overflow),
                riglite::agent::completion::PromptError::Cancelled { reason, .. }
                | riglite::agent::completion::PromptError::Interrupted { reason, .. } => {
                    Some(StreamItem::Cancelled {
                        reason: reason.clone(),
                    })
                }
                _ => {
                    let message = e.to_string();
                    if crate::retry::is_context_length_error(&message) {
                        // The provider itself rejected the request as too long:
                        // a genuine overflow that slipped past the trigger, so
                        // it compacts too.
                        Some(StreamItem::Overflow)
                    } else {
                        // Every error from the turn retries: connection
                        // failures keep their specific label, everything else
                        // falls back to the generic one.
                        let reason = crate::retry::classify_connection_error(&e)
                            .map(|failure| failure.reason)
                            .unwrap_or_else(|| "Turn error".to_string());
                        Some(StreamItem::Error { message, reason })
                    }
                }
            }
        }
    });
    // `futures`' `filter_map` takes a future per item; `ready` makes the
    // drop of unhandled items synchronous and allocation-free.
    let main = main.filter_map(std::future::ready);
    Box::pin(merge_streams(main, receivers))
}

pub(super) fn merge_streams(
    main: impl futures_core::Stream<Item = StreamItem> + Send + 'static,
    receivers: Vec<tokio::sync::mpsc::Receiver<StreamItem>>,
) -> StreamStream {
    use futures_util::stream::select_all;
    use std::pin::Pin;

    let mut streams: Vec<Pin<Box<dyn futures_core::Stream<Item = StreamItem> + Send>>> = Vec::new();
    streams.push(Box::pin(main));
    for rx in receivers {
        streams.push(Box::pin(tokio_rx_stream(rx)));
    }
    Box::pin(select_all(streams))
}

pub(super) fn tokio_rx_stream(
    rx: tokio::sync::mpsc::Receiver<StreamItem>,
) -> impl futures_core::Stream<Item = StreamItem> {
    use futures_util::stream::unfold;
    unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}
