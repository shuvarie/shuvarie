use super::*;

impl Store {
    pub async fn list_sessions(&mut self) -> Result<Vec<SessionSummary>> {
        let locked = self.locked_session_ids(now_ms()).await?;
        let workspace = self.workspace_sessions().await?;
        let sessions = Session::filter(Session::fields().session_type().eq(SessionType::Main))
            .latest_by(Session::fields().updated_at())
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;

        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            if let Some(claimed) = &workspace
                && !claimed.contains(&s.id)
            {
                continue;
            }
            let count = self
                .message_count(s.id)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
            out.push(SessionSummary {
                id: s.id,
                title: s.title,
                message_count: count,
                updated_at_epoch_ms: s.updated_at.as_millisecond(),
                in_use: locked.contains(&s.id),
            });
        }
        Ok(out)
    }

    pub async fn load_session(&mut self, id: uuid::Uuid) -> Result<StoredSession> {
        let session = Session::filter_by_id(id)
            .first()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?
            .ok_or(DbError::NotFound { id })?;
        let messages = self.messages_for_session(id).await?;
        let tool_calls = self.tool_calls_for_session(id).await?;
        let scroll = scroll_of(&session);
        Ok(StoredSession {
            id: session.id,
            title: session.title,
            provider: session.provider,
            model: session.model,
            scene: session.scene,
            worktree: session.worktree,
            leaf_id: session.leaf_id,
            summary_id: session.summary_id,
            summary_cut_id: session.summary_cut_id,
            prev_summary_id: session.prev_summary_id,
            prev_cut_id: session.prev_cut_id,
            messages,
            tool_calls,
            scroll,
            created_at: session.created_at,
            updated_at: session.updated_at,
        })
    }

    pub async fn most_recent_session(&mut self) -> Result<Option<StoredSession>> {
        let workspace = self.workspace_sessions().await?;
        let latest = Session::filter(Session::fields().session_type().eq(SessionType::Main))
            .latest_by(Session::fields().updated_at())
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        let session = match &workspace {
            None => latest.into_iter().next(),
            Some(claimed) => latest.into_iter().find(|s| claimed.contains(&s.id)),
        };
        let Some(session) = session else {
            return Ok(None);
        };
        let messages = self.messages_for_session(session.id).await?;
        let tool_calls = self.tool_calls_for_session(session.id).await?;
        let scroll = scroll_of(&session);
        Ok(Some(StoredSession {
            id: session.id,
            title: session.title,
            provider: session.provider,
            model: session.model,
            scene: session.scene,
            worktree: session.worktree,
            leaf_id: session.leaf_id,
            summary_id: session.summary_id,
            summary_cut_id: session.summary_cut_id,
            prev_summary_id: session.prev_summary_id,
            prev_cut_id: session.prev_cut_id,
            messages,
            tool_calls,
            scroll,
            created_at: session.created_at,
            updated_at: session.updated_at,
        }))
    }

    pub async fn create_session(
        &mut self,
        title: &str,
        provider: Option<&str>,
        model: Option<&str>,
        scene: Option<&str>,
    ) -> Result<uuid::Uuid> {
        self.create_session_with_worktree(title, provider, model, scene, None)
            .await
    }

    /// [`Self::create_session`] recording the linked git worktree the
    /// session runs in (`None` = the main worktree).
    pub async fn create_session_with_worktree(
        &mut self,
        title: &str,
        provider: Option<&str>,
        model: Option<&str>,
        scene: Option<&str>,
        worktree: Option<&str>,
    ) -> Result<uuid::Uuid> {
        let id = self
            .insert_session(
                title,
                provider,
                model,
                scene,
                SessionType::Main,
                None,
                worktree,
            )
            .await?;
        self.claim_session(id)?;
        Ok(id)
    }

    pub async fn create_worker_session(
        &mut self,
        title: &str,
        provider: Option<&str>,
        model: Option<&str>,
        parent_id: uuid::Uuid,
    ) -> Result<uuid::Uuid> {
        self.insert_session(
            title,
            provider,
            model,
            None,
            SessionType::Worker,
            Some(parent_id),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn insert_session(
        &mut self,
        title: &str,
        provider: Option<&str>,
        model: Option<&str>,
        scene: Option<&str>,
        session_type: SessionType,
        parent_id: Option<uuid::Uuid>,
        worktree: Option<&str>,
    ) -> Result<uuid::Uuid> {
        let session = toasty::create!(Session {
            title: title.to_string(),
            provider: provider.map(|p| p.to_string()),
            model: model.map(|m| m.to_string()),
            scene: scene.map(|s| s.to_string()),
            worktree: worktree.map(|w| w.to_string()),
            session_type,
            parent_id,
        })
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(session.id)
    }

    pub async fn delete_session(&mut self, id: uuid::Uuid) -> Result<()> {
        Session::filter_by_id(id)
            .delete()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        toasty::sql::statement("DELETE FROM session_locks WHERE session_id = ?1")
            .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        self.unclaim_session(id)?;
        Ok(())
    }

    pub(super) async fn messages_for_session(
        &mut self,
        id: uuid::Uuid,
    ) -> Result<Vec<StoredMessage>> {
        let messages = Message::filter_by_session_id(id)
            .order_by(Message::fields().seq().asc())
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        let mut stored: Vec<StoredMessage> =
            messages.into_iter().map(StoredMessage::from).collect();
        let attachments = MessageAttachment::filter_by_session_id(id)
            .order_by(MessageAttachment::fields().seq().asc())
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        let mut by_msg: HashMap<u64, Vec<shuvarie_types::Attachment>> = HashMap::new();
        for row in attachments {
            by_msg.entry(row.message_id).or_default().push(row.into());
        }
        for message in &mut stored {
            if let Some(list) = by_msg.remove(&message.id) {
                message.attachments = list;
            }
        }
        Ok(stored)
    }

    pub(super) async fn message_count(&mut self, session_id: uuid::Uuid) -> Result<u64> {
        let count: u64 = Message::filter_by_session_id(session_id)
            .count()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(count)
    }

    pub(super) async fn next_seq(&mut self, session_id: uuid::Uuid) -> Result<u64> {
        let last = Message::filter_by_session_id(session_id)
            .latest_by(Message::fields().seq())
            .first()
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(last.map(|m| m.seq + 1).unwrap_or(0))
    }

    pub(super) async fn touch_session(&mut self, id: uuid::Uuid) -> Result<()> {
        let now = jiff::Timestamp::now();
        let update = Session::update_by_id(id).updated_at(now);
        update
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    /// Persist a session's chat scroll position. A raw update bypasses the
    /// model's auto-timestamp, so `updated_at` is untouched and scrolling
    /// never reorders the session list.
    pub async fn set_scroll(&mut self, id: uuid::Uuid, scroll: StoredScroll) -> Result<()> {
        toasty::sql::statement(
            "UPDATE sessions SET scroll_sticky = ?1, scroll_turn = ?2, scroll_row = ?3 \
             WHERE id = ?4",
        )
        .bind_typed(scroll.sticky, db::Type::Boolean)
        .bind_typed(
            scroll.anchor.map(|(turn, _)| turn),
            db::Type::UnsignedInteger(8),
        )
        .bind_typed(
            scroll.anchor.map(|(_, row)| row),
            db::Type::UnsignedInteger(8),
        )
        .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    /// Rename a session. A raw update bypasses the model's auto-timestamp, so
    /// `updated_at` is untouched and renaming never reorders the session list.
    pub async fn set_title(&mut self, id: uuid::Uuid, title: &str) -> Result<()> {
        toasty::sql::statement("UPDATE sessions SET title = ?1 WHERE id = ?2")
            .bind_typed(title, db::Type::Text)
            .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    /// Compare-and-swap rename: replaces the title only while it still holds
    /// `expected`. The background title generator uses this to upgrade the
    /// provisional title without clobbering a manual rename that happened
    /// meanwhile. Returns whether the row was updated; like [`Self::set_title`],
    /// `updated_at` is untouched.
    pub async fn set_title_if(
        &mut self,
        id: uuid::Uuid,
        expected: &str,
        title: &str,
    ) -> Result<bool> {
        let updated =
            toasty::sql::statement("UPDATE sessions SET title = ?1 WHERE id = ?2 AND title = ?3")
                .bind_typed(title, db::Type::Text)
                .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
                .bind_typed(expected, db::Type::Text)
                .exec(&mut self.db)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(updated > 0)
    }

    /// Set the session's active scene. A raw update bypasses the model's
    /// auto-timestamp, so `updated_at` is untouched and a scene switch never
    /// reorders the session list.
    pub async fn set_scene(&mut self, id: uuid::Uuid, scene: Option<&str>) -> Result<()> {
        toasty::sql::statement("UPDATE sessions SET scene = ?1 WHERE id = ?2")
            .bind_typed(scene, db::Type::Text)
            .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    /// Record the linked worktree the session is currently running in
    /// (`None` = the main worktree). A raw update keeps `updated_at` as is,
    /// like [`Self::set_scene`].
    pub async fn set_worktree(&mut self, id: uuid::Uuid, worktree: Option<&str>) -> Result<()> {
        toasty::sql::statement("UPDATE sessions SET worktree = ?1 WHERE id = ?2")
            .bind_typed(worktree, db::Type::Text)
            .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }
}
