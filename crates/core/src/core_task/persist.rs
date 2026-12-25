use super::*;

/// Tool records whose assistant message falls in the compaction span, with
/// message indices matching the walked path slice so the transcript
/// serializer can attach them to their messages.
pub(super) fn span_tool_records(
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

pub(super) async fn ensure_assistant_row(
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

pub(super) fn serialize_file_change(
    fc: &Option<FileChange>,
) -> (String, Option<String>, Option<String>) {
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
pub(super) fn resume_seam(delta: &str) -> String {
    if delta.starts_with('\n') {
        delta.to_string()
    } else {
        format!("\n\n{delta}")
    }
}

/// Killed records for the tool calls of an interrupted turn that never
/// returned: no output, `ok: false`, flagged killed, duration up to the cut.
pub(super) fn killed_records(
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
pub(super) async fn cut_turn_cancelled(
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

pub(super) async fn persist_interrupted_turn(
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
pub(super) async fn record_and_broadcast_model_use(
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
pub(super) async fn export_session(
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

pub(super) fn build_client(
    pc: &ProviderConfig,
    event_tx: &Sender<Event>,
) -> Result<ProviderClient, String> {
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
pub(super) async fn handle_auth_provider_login(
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
pub(super) async fn persist_stream_error(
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
