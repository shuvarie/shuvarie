use super::*;

/// The active path's message ids, root → tip: the parent chain from the
/// stored leaf, with [`shuvarie_db::EMPTY_LEAF`] meaning a cleared path (an
/// empty chain) and the newest message as a fallback for legacy unset or
/// dangling leaves. The `seen` guard makes a corrupt parent cycle terminate.
pub(super) fn chain_of(stored: &shuvarie_db::StoredSession) -> Vec<u64> {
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
pub(super) fn subtree_contains(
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
pub(super) async fn delete_branch(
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
pub(super) async fn fork_session(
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
pub(super) async fn summarizer_for(ctx: &mut CoreCtx) -> Option<(ProviderClient, String)> {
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
pub(super) async fn compact_active_path(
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
pub(super) fn resume_start(
    stored: &shuvarie_db::StoredSession,
    path: &[shuvarie_db::StoredMessage],
) -> usize {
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
pub(super) async fn restore_compaction(
    store: &mut Store,
    session_id: uuid::Uuid,
) -> Result<bool, String> {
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
pub(super) async fn reload_session(
    ctx: &mut CoreCtx,
    session_id: uuid::Uuid,
) -> Result<Session, String> {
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
pub(super) async fn reload_and_emit(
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
