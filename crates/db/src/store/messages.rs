use super::*;

impl Store {
    pub async fn append_message(
        &mut self,
        session_id: uuid::Uuid,
        parent_id: Option<u64>,
        role: Role,
        content: &str,
    ) -> Result<StoredMessage> {
        let seq = self.next_seq(session_id).await?;
        let msg = toasty::create!(Message {
            session_id,
            parent_id,
            seq,
            role: MsgRole::from(role),
            content: content.to_string(),
            reasoning: String::new(),
            text_segments: String::new(),
            interrupted: false,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            cost: 0.0,
            summary: false,
            request_json: String::new(),
            model_code: None,
            scene: None,
            duration_ms: None,
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        self.touch_session(session_id).await?;
        self.set_active_leaf(session_id, Some(msg.id)).await?;
        Ok(StoredMessage::from(msg))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn append_assistant_message(
        &mut self,
        session_id: uuid::Uuid,
        parent_id: Option<u64>,
        content: &str,
        reasoning: &[ReasoningSegment],
        text_segments: &[TextSegment],
        interrupted: bool,
        usage: TokenUsage,
        cost: f64,
        request: &TokenUsage,
        attribution: &Attribution,
        duration_ms: Option<u64>,
    ) -> Result<StoredMessage> {
        let seq = self.next_seq(session_id).await?;
        let msg = toasty::create!(Message {
            session_id,
            parent_id,
            seq,
            role: MsgRole::Assistant,
            content: content.to_string(),
            reasoning: encode_reasoning(reasoning),
            text_segments: encode_text_segments(text_segments),
            interrupted,
            input_tokens: usage.input_tokens.unwrap_or(0),
            output_tokens: usage.output_tokens.unwrap_or(0),
            total_tokens: usage.total_tokens.unwrap_or(0),
            cached_input_tokens: usage.cached_input_tokens.unwrap_or(0),
            reasoning_tokens: usage.reasoning_tokens.unwrap_or(0),
            cost,
            summary: false,
            request_json: serde_json::to_string(request).unwrap_or_default(),
            model_code: attribution.model_code.clone(),
            scene: attribution.scene.clone(),
            duration_ms,
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        self.touch_session(session_id).await?;
        self.set_active_leaf(session_id, Some(msg.id)).await?;
        Ok(StoredMessage::from(msg))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_message(
        &mut self,
        message_id: u64,
        content: &str,
        reasoning: &[ReasoningSegment],
        text_segments: &[TextSegment],
        interrupted: bool,
        usage: TokenUsage,
        cost: f64,
        request: &TokenUsage,
        attribution: &Attribution,
        duration_ms: Option<u64>,
    ) -> Result<()> {
        Message::update_by_id(message_id)
            .content(content.to_string())
            .reasoning(encode_reasoning(reasoning))
            .text_segments(encode_text_segments(text_segments))
            .interrupted(interrupted)
            .input_tokens(usage.input_tokens.unwrap_or(0))
            .output_tokens(usage.output_tokens.unwrap_or(0))
            .total_tokens(usage.total_tokens.unwrap_or(0))
            .cached_input_tokens(usage.cached_input_tokens.unwrap_or(0))
            .reasoning_tokens(usage.reasoning_tokens.unwrap_or(0))
            .cost(cost)
            .request_json(serde_json::to_string(request).unwrap_or_default())
            .model_code(attribution.model_code.clone())
            .scene(attribution.scene.clone())
            .duration_ms(duration_ms)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    pub async fn append_summary(
        &mut self,
        session_id: uuid::Uuid,
        parent_id: Option<u64>,
        content: &str,
    ) -> Result<StoredMessage> {
        let seq = self.next_seq(session_id).await?;
        let msg = toasty::create!(Message {
            session_id,
            parent_id,
            seq,
            role: MsgRole::Assistant,
            content: content.to_string(),
            reasoning: String::new(),
            text_segments: String::new(),
            interrupted: false,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            cost: 0.0,
            summary: true,
            request_json: String::new(),
            model_code: None,
            scene: None,
            duration_ms: None,
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        self.touch_session(session_id).await?;
        self.set_active_leaf(session_id, Some(msg.id)).await?;
        Ok(StoredMessage::from(msg))
    }

    /// Append a checkpoint row and return it.
    ///
    /// The row is a **root of its own**, not a link in the session's chain: a
    /// compaction no longer rewrites the transcript, so nothing hangs from the
    /// checkpoint and the active leaf is left where it was. The session's
    /// `summary_id`/`summary_cut_id` are what make it the view's first message
    /// ([`Self::set_checkpoint`]).
    pub async fn append_checkpoint(
        &mut self,
        session_id: uuid::Uuid,
        content: &str,
    ) -> Result<StoredMessage> {
        let seq = self.next_seq(session_id).await?;
        let msg = toasty::create!(Message {
            session_id,
            parent_id: None,
            seq,
            role: MsgRole::Assistant,
            content: content.to_string(),
            reasoning: String::new(),
            text_segments: String::new(),
            interrupted: false,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            cost: 0.0,
            summary: true,
            request_json: String::new(),
            model_code: None,
            scene: None,
            duration_ms: None,
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        self.touch_session(session_id).await?;
        Ok(StoredMessage::from(msg))
    }

    /// Point `session` at a checkpoint, remembering the one it replaces.
    ///
    /// `summary` and `cut` of `None` mean the session sends its whole transcript
    /// again, which is what undo falls back to on the first compaction.
    pub async fn set_checkpoint(
        &mut self,
        session: uuid::Uuid,
        summary: Option<u64>,
        cut: Option<u64>,
        prev_summary: Option<u64>,
        prev_cut: Option<u64>,
    ) -> Result<()> {
        toasty::update!(Session::filter_by_id(session) {
            summary_id: summary,
            summary_cut_id: cut,
            prev_summary_id: prev_summary,
            prev_cut_id: prev_cut,
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        self.touch_session(session).await?;
        Ok(())
    }

    pub async fn set_interrupted(&mut self, message_id: u64, interrupted: bool) -> Result<()> {
        Message::update_by_id(message_id)
            .interrupted(interrupted)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn append_tool_call(
        &mut self,
        session_id: uuid::Uuid,
        message_id: u64,
        seq: u64,
        name: &str,
        args_json: &str,
        output: &str,
        stderr: &str,
        ok: bool,
        killed: bool,
        worker: Option<&str>,
        file_change_json: &str,
        original_content: Option<&str>,
        new_content: Option<&str>,
        duration_ms: u64,
        transcript: &str,
    ) -> Result<u64> {
        let tc = toasty::create!(ToolCall {
            session_id,
            message_id,
            seq,
            name: name.to_string(),
            args_json: args_json.to_string(),
            output: output.to_string(),
            stderr: stderr.to_string(),
            ok,
            killed,
            worker: worker.map(|s| s.to_string()),
            file_change_json: file_change_json.to_string(),
            original_content: original_content.map(|s| s.to_string()),
            new_content: new_content.map(|s| s.to_string()),
            duration_ms,
            transcript: transcript.to_string(),
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(tc.id)
    }

    pub async fn tool_calls_for_message(&mut self, message_id: u64) -> Result<Vec<StoredToolCall>> {
        let rows = ToolCall::filter_by_message_id(message_id)
            .order_by(ToolCall::fields().seq().asc())
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(rows.into_iter().map(StoredToolCall::from).collect())
    }

    pub(super) async fn tool_calls_for_session(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<Vec<StoredToolCall>> {
        let rows = ToolCall::filter_by_session_id(session_id)
            .order_by(ToolCall::fields().seq().asc())
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(rows.into_iter().map(StoredToolCall::from).collect())
    }

    pub async fn last_turn(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<Option<(StoredMessage, StoredMessage)>> {
        let messages = self.messages_for_session(session_id).await?;
        let mut i = messages.len();
        while i >= 2 {
            i -= 1;
            if messages[i].role == MsgRole::Assistant && messages[i - 1].role == MsgRole::User {
                return Ok(Some((messages[i - 1].clone(), messages[i].clone())));
            }
        }
        Ok(None)
    }

    pub async fn delete_message(&mut self, message_id: u64) -> Result<()> {
        MessageAttachment::filter_by_message_id(message_id)
            .delete()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Message::delete_by_id(&mut self.db, message_id)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        self.gc_attachment_blobs().await?;
        Ok(())
    }

    pub async fn delete_tool_calls_for_message(&mut self, message_id: u64) -> Result<()> {
        ToolCall::filter_by_message_id(message_id)
            .delete()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }
}
