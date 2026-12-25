use super::*;

/// Forward one `/btw` side-question stream to the TUI as
/// [`Event::SideQuestion`]. This is the main turn loop's event mapping without
/// any persistence, session mutation, usage accounting, or compaction: a side
/// question is a detached fork whose only output is the panel.
pub(super) async fn stream_side_question_to_events(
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
                title,
                instruction,
                call_id,
            } => {
                let started = std::time::Instant::now();
                let args_json =
                    serde_json::json!({ "title": title, "instruction": instruction }).to_string();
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
                            title,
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
pub(super) async fn stream_stream_to_events(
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
                title,
                instruction,
                call_id,
            } => {
                // A `subagent` spawn opened: it is a tool call of the main
                // agent's own batch (so it queues against the same concurrency
                // budget) and its inner chat is tracked under its call id.
                let started = std::time::Instant::now();
                let args_json =
                    serde_json::json!({ "title": title, "instruction": instruction }).to_string();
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
                        title,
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
