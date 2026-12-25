use super::*;

impl Store {
    /// Point the session's active branch at a (possibly new) tip; `None`
    /// clears it to an empty active path. A raw update bypasses the model's
    /// auto-timestamp, so `updated_at` is untouched.
    pub async fn set_active_leaf(&mut self, id: uuid::Uuid, leaf_id: Option<u64>) -> Result<()> {
        toasty::sql::statement("UPDATE sessions SET leaf_id = ?1 WHERE id = ?2")
            .bind_typed(leaf_id.unwrap_or(EMPTY_LEAF), db::Type::UnsignedInteger(8))
            .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    /// Write a leaf id verbatim, `None` storing SQL `NULL`: the "unset"
    /// shape format-1 session files use for a tip the loader reconstructs
    /// from the newest message.
    pub(super) async fn store_leaf_raw(
        &mut self,
        id: uuid::Uuid,
        leaf_id: Option<u64>,
    ) -> Result<()> {
        toasty::sql::statement("UPDATE sessions SET leaf_id = ?1 WHERE id = ?2")
            .bind_typed(leaf_id, db::Type::UnsignedInteger(8))
            .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    /// Reparent a message under a new parent (branch building for forks and
    /// compaction summaries).
    pub async fn set_message_parent(&mut self, message_id: u64, parent: Option<u64>) -> Result<()> {
        Message::update_by_id(message_id)
            .parent_id(parent)
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    /// Delete a branch: the message `root_id` and all of its descendants,
    /// together with their tool calls and embeddings. Returns the deleted
    /// message ids. The caller must move the active leaf out of the subtree
    /// first (core rewinds it to the deleted node's parent).
    pub async fn delete_branch(
        &mut self,
        session_id: uuid::Uuid,
        root_id: u64,
    ) -> Result<Vec<u64>> {
        let rows = toasty::sql::query("SELECT id, parent_id FROM messages WHERE session_id = ?1")
            .bind_typed(session_id.as_bytes().to_vec(), db::Type::Blob)
            .column_types([Type::I64, Type::I64])
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
        for row in rows {
            let toasty::stmt::Value::Record(fields) = row else {
                continue;
            };
            let get_u64 = |i: usize| -> Option<u64> {
                match &fields[i] {
                    toasty::stmt::Value::I64(v) => Some(*v as u64),
                    toasty::stmt::Value::U64(v) => Some(*v),
                    _ => None,
                }
            };
            if let (Some(id), parent) = (get_u64(0), get_u64(1)) {
                children.entry(parent.unwrap_or(0)).or_default().push(id);
            }
        }
        let mut subtree = Vec::new();
        let mut queue = vec![root_id];
        while let Some(id) = queue.pop() {
            subtree.push(id);
            if let Some(kids) = children.remove(&id) {
                queue.extend(kids);
            }
        }
        for id in &subtree {
            ToolCall::filter_by_message_id(*id)
                .delete()
                .exec(&mut self.db)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
            MessageEmbedding::filter_by_message_id(*id)
                .delete()
                .exec(&mut self.db)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
            MessageAttachment::filter_by_message_id(*id)
                .delete()
                .exec(&mut self.db)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
            Message::delete_by_id(&mut self.db, *id)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
        }
        self.gc_attachment_blobs().await?;
        Ok(subtree)
    }
}
