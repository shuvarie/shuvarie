use super::*;

impl Store {
    pub async fn acquire_session_lock(
        &mut self,
        session_id: uuid::Uuid,
        now_ms: i64,
    ) -> Result<LockAcquire> {
        let Some(client_id) = self.client_id.clone() else {
            return Ok(LockAcquire::Acquired);
        };
        let cutoff = now_ms - SESSION_LOCK_TTL_MS;
        if let Some((holder, beat)) = self.lock_row(session_id).await? {
            if holder == client_id.as_ref() {
                self.touch_session_lock(session_id, now_ms).await?;
                return Ok(LockAcquire::Ours);
            }
            if beat >= cutoff {
                return Ok(LockAcquire::Held);
            }
            let taken = self
                .takeover_session_lock(session_id, &client_id, now_ms, cutoff)
                .await?;
            return Ok(if taken > 0 {
                LockAcquire::Acquired
            } else {
                LockAcquire::Held
            });
        }
        match toasty::sql::statement(
            "INSERT INTO session_locks (session_id, client_id, beat) VALUES (?1, ?2, ?3)",
        )
        .bind_typed(session_id.as_bytes().to_vec(), db::Type::Blob)
        .bind_typed(client_id.to_string(), db::Type::Text)
        .bind(now_ms)
        .exec(&mut self.db)
        .await
        {
            Ok(_) => Ok(LockAcquire::Acquired),
            Err(_) => {
                let taken = self
                    .takeover_session_lock(session_id, &client_id, now_ms, cutoff)
                    .await?;
                Ok(if taken > 0 {
                    LockAcquire::Acquired
                } else {
                    LockAcquire::Held
                })
            }
        }
    }

    pub async fn touch_session_lock(
        &mut self,
        session_id: uuid::Uuid,
        now_ms: i64,
    ) -> Result<bool> {
        let Some(client_id) = self.client_id.clone() else {
            return Ok(true);
        };
        let updated = toasty::sql::statement(
            "UPDATE session_locks SET beat = ?1 WHERE session_id = ?2 AND client_id = ?3",
        )
        .bind(now_ms)
        .bind_typed(session_id.as_bytes().to_vec(), db::Type::Blob)
        .bind_typed(client_id.to_string(), db::Type::Text)
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(updated > 0)
    }

    pub async fn release_session_lock(&mut self, session_id: uuid::Uuid) -> Result<()> {
        let Some(client_id) = self.client_id.clone() else {
            return Ok(());
        };
        toasty::sql::statement(
            "DELETE FROM session_locks WHERE session_id = ?1 AND client_id = ?2",
        )
        .bind_typed(session_id.as_bytes().to_vec(), db::Type::Blob)
        .bind_typed(client_id.to_string(), db::Type::Text)
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    pub async fn locked_by_other(&mut self, session_id: uuid::Uuid, now_ms: i64) -> Result<bool> {
        let cutoff = now_ms - SESSION_LOCK_TTL_MS;
        Ok(match self.lock_row(session_id).await? {
            Some((holder, beat)) => {
                beat >= cutoff && Some(holder.as_str()) != self.client_id.as_deref()
            }
            None => false,
        })
    }

    pub(super) async fn ensure_session_locks(&mut self) -> Result<()> {
        toasty::sql::statement(
            "CREATE TABLE IF NOT EXISTS session_locks ( \
                 session_id BLOB PRIMARY KEY, \
                 client_id TEXT NOT NULL, \
                 beat INTEGER NOT NULL)",
        )
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(())
    }

    pub(super) async fn lock_row(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<Option<(String, i64)>> {
        let rows =
            toasty::sql::query("SELECT client_id, beat FROM session_locks WHERE session_id = ?1")
                .bind_typed(session_id.as_bytes().to_vec(), db::Type::Blob)
                .column_types([Type::String, Type::I64])
                .exec(&mut self.db)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
        Ok(rows.into_iter().next().and_then(|row| match row {
            toasty::stmt::Value::Record(fields) => Some((
                match &fields[0] {
                    toasty::stmt::Value::String(s) => s.clone(),
                    _ => String::new(),
                },
                match &fields[1] {
                    toasty::stmt::Value::I64(v) => *v,
                    _ => 0,
                },
            )),
            _ => None,
        }))
    }

    pub(super) async fn takeover_session_lock(
        &mut self,
        session_id: uuid::Uuid,
        client_id: &str,
        now_ms: i64,
        cutoff: i64,
    ) -> Result<u64> {
        toasty::sql::statement(
            "UPDATE session_locks SET client_id = ?2, beat = ?3 \
             WHERE session_id = ?1 AND client_id != ?2 AND beat < ?4",
        )
        .bind_typed(session_id.as_bytes().to_vec(), db::Type::Blob)
        .bind_typed(client_id.to_string(), db::Type::Text)
        .bind(now_ms)
        .bind(cutoff)
        .exec(&mut self.db)
        .await
        .map_err(|e| DbError::Query(e.to_string()))
    }

    pub(super) async fn locked_session_ids(&mut self, now_ms: i64) -> Result<HashSet<uuid::Uuid>> {
        let cutoff = now_ms - SESSION_LOCK_TTL_MS;
        let client_id = self.client_id.clone();
        let query = match &client_id {
            Some(client) => toasty::sql::query(
                "SELECT session_id FROM session_locks WHERE beat >= ?1 AND client_id != ?2",
            )
            .bind(cutoff)
            .bind_typed(client.to_string(), db::Type::Text),
            None => toasty::sql::query("SELECT session_id FROM session_locks WHERE beat >= ?1")
                .bind(cutoff),
        };
        let rows = query
            .column_types([Type::Bytes])
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        let mut out = HashSet::new();
        for row in rows {
            if let toasty::stmt::Value::Record(fields) = row
                && let toasty::stmt::Value::Bytes(b) = &fields[0]
                && let Ok(id) = uuid::Uuid::from_slice(b)
            {
                out.insert(id);
            }
        }
        Ok(out)
    }
}
