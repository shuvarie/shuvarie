use super::*;

impl Store {
    /// Restore a [`SessionFile`] as a new session row: the file's session id
    /// is kept when free (else a fresh UUID v7 is minted), message and tool
    /// call ids are regenerated (original ids remap to the new parents), the
    /// leaf and scroll carry over, and the row timestamps are preserved.
    /// Imports as a `Main` session regardless of the source's shape.
    pub async fn import_session(&mut self, file: &SessionFile) -> Result<uuid::Uuid> {
        let mut id = file.session.id;
        if self.session_row_exists(id).await? {
            id = uuid::Uuid::now_v7();
        }

        let now = jiff::Timestamp::now();
        let created_at = timestamp_from_millis(file.session.created_at, now);
        let updated_at = timestamp_from_millis(file.session.updated_at, created_at);
        toasty::create!(Session {
            id,
            title: file.session.title.clone(),
            provider: file.session.provider.clone(),
            model: file.session.model.clone(),
            scene: file.session.scene.clone(),
            worktree: file.session.worktree.clone(),
            session_type: SessionType::Main,
            parent_id: None,
            created_at,
            updated_at,
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;

        if let Err(e) = self.import_messages(id, file).await {
            self.delete_imported_rows(id).await;
            return Err(e);
        }
        self.claim_session(id)?;
        Ok(id)
    }

    pub(super) async fn session_row_exists(&mut self, id: uuid::Uuid) -> Result<bool> {
        Ok(Session::filter_by_id(id)
            .first()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?
            .is_some())
    }

    /// Best-effort cleanup when an import fails partway through its inserts.
    pub(super) async fn delete_imported_rows(&mut self, session_id: uuid::Uuid) {
        for sql in [
            "DELETE FROM tool_calls WHERE session_id = ?1",
            "DELETE FROM message_attachments WHERE session_id = ?1",
            "DELETE FROM messages WHERE session_id = ?1",
            "DELETE FROM sessions WHERE id = ?1",
        ] {
            let _ = toasty::sql::statement(sql)
                .bind_typed(session_id.as_bytes().to_vec(), db::Type::Blob)
                .exec(&mut self.db)
                .await;
        }
        let _ = self.gc_attachment_blobs().await;
    }

    pub(super) async fn import_messages(
        &mut self,
        session_id: uuid::Uuid,
        file: &SessionFile,
    ) -> Result<()> {
        let mut messages: Vec<&FileMessage> = file.messages.iter().collect();
        messages.sort_by_key(|m| m.seq);
        let mut id_map: HashMap<u64, u64> = HashMap::new();
        for m in messages {
            let parent_id = m.parent_id.and_then(|p| id_map.get(&p).copied());
            let msg = toasty::create!(Message {
                session_id,
                parent_id,
                seq: m.seq,
                role: m.role,
                content: m.content.clone(),
                reasoning: encode_reasoning(&m.reasoning),
                text_segments: encode_text_segments(&m.text_segments),
                interrupted: m.interrupted,
                input_tokens: m.input_tokens,
                output_tokens: m.output_tokens,
                total_tokens: m.total_tokens,
                cached_input_tokens: m.cached_input_tokens,
                reasoning_tokens: m.reasoning_tokens,
                cost: m.cost,
                summary: m.summary,
                request_json: serde_json::to_string(&m.request).unwrap_or_default(),
                model_code: m.model_code.clone(),
                scene: m.scene.clone(),
                duration_ms: m.duration_ms,
            })
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
            id_map.insert(m.id, msg.id);

            for att in &m.attachments {
                if let Some(content) = Self::decode_attachment_content(att) {
                    self.put_blob_once(&att.sha256, &content).await?;
                }
                toasty::create!(MessageAttachment {
                    message_id: msg.id,
                    session_id,
                    seq: att.seq,
                    kind: StoredAttachmentKind::from(att.kind),
                    name: att.name.clone(),
                    media_type: att.media_type.clone(),
                    size: att.size,
                    sha256: att.sha256.clone(),
                })
                .exec(&mut self.db)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
            }
        }

        for tc in &file.tool_calls {
            let Some(&message_id) = id_map.get(&tc.message_id) else {
                continue;
            };
            toasty::create!(ToolCall {
                session_id,
                message_id,
                seq: tc.seq,
                name: tc.name.clone(),
                args_json: tc.args_json.clone(),
                output: tc.output.clone(),
                stderr: tc.stderr.clone(),
                ok: tc.ok,
                killed: tc.killed,
                worker: tc.worker.clone(),
                file_change_json: tc.file_change_json.clone(),
                original_content: tc.original_content.clone(),
                new_content: tc.new_content.clone(),
                duration_ms: tc.duration_ms,
                transcript: tc.transcript.clone(),
            })
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        }

        let leaf_id = match file.session.leaf_id {
            Some(EMPTY_LEAF) => Some(EMPTY_LEAF),
            Some(id) => id_map.get(&id).copied(),
            None => None,
        };
        self.store_leaf_raw(session_id, leaf_id).await?;
        self.set_scroll(session_id, file.scroll).await?;
        Ok(())
    }
}
