use super::*;

impl Store {
    pub fn default_path() -> PathBuf {
        PathBuf::from(WORKSPACE_DIR_NAME).join("data.db")
    }

    /// [`Self::default_path`] under an explicit workspace root, so one process
    /// can reach the local database of a directory other than its own cwd (a
    /// TUI tab pointed somewhere else).
    pub fn default_path_at(root: &Path) -> PathBuf {
        root.join(WORKSPACE_DIR_NAME).join(GLOBAL_DB_FILE)
    }

    /// The store a core task for `root` runs on: with `global_store` off, that
    /// workspace's own `<root>/.shuvarie/data.db`; with it on, the shared store
    /// in the platform data dir, with directory tracking pinned to `root` so
    /// tabs in different workspaces do not claim each other's sessions.
    ///
    /// Opening is not free of side effects: the global store purges sessions
    /// no workspace claims, so open one per workspace and clone it for further
    /// consumers (`Store: Clone` shares the connection) rather than reopening.
    pub async fn for_workspace(root: &Path, global_store: bool) -> Result<Self> {
        if global_store {
            let data_dir = shuvarie_config::data_dir()
                .map_err(|e| DbError::Open(format!("resolve data dir: {e}")))?;
            Self::open_global_in(&data_dir, root).await
        } else {
            Self::open(&Self::default_path_at(root)).await
        }
    }

    pub async fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            let created = !parent.exists();
            std::fs::create_dir_all(parent)
                .map_err(|e| DbError::Open(format!("create dir {}: {e}", parent.display())))?;
            if created && parent.file_name() == Some(std::ffi::OsStr::new(WORKSPACE_DIR_NAME)) {
                let gitignore = parent.join(".gitignore");
                std::fs::write(&gitignore, "*\n")
                    .map_err(|e| DbError::Open(format!("write {}: {e}", gitignore.display())))?;
            }
        }
        Self::open_turso(path).await
    }

    pub async fn open_in_memory() -> Result<Self> {
        Self::open_with_driver(new_default_in_memory_driver()).await
    }

    /// Opens the store from a file-backed Turso driver, recovering from a
    /// stale multiprocess-WAL auxiliary file set when open fails with a WAL
    /// short read.
    pub(super) async fn open_turso(path: &Path) -> Result<Self> {
        match Self::open_with_driver(new_default_driver(path)).await {
            Ok(store) => Ok(store),
            Err(err) if is_wal_short_read(&err) => Self::open_turso_recovering(path).await,
            Err(err) => Err(err),
        }
    }

    /// Recovery ladder for the stale multiprocess-WAL authority (see
    /// [`WAL_SHORT_READ_ERROR`]):
    ///
    /// 1. Drop only the stale `-tshm` coordination map. The next open then
    ///    falls back to the engine's own WAL disk scan, which rebuilds the
    ///    snapshot from the file and stops at the last valid commit frame —
    ///    whatever remains valid in `-wal` is still recovered.
    /// 2. If open still fails with a WAL short read, the `-wal` file itself is
    ///    unusable (truncated, headerless, or salt-mismatched): drop it too and
    ///    reopen, falling back to the last checkpointed main file. This loses
    ///    only the uncheckpointed tail that was already unreadable.
    pub(super) async fn open_turso_recovering(path: &Path) -> Result<Self> {
        remove_wal_aux_file(path, TSHM_SUFFIX);
        match Self::open_with_driver(new_default_driver(path)).await {
            Ok(store) => Ok(store),
            Err(err) if is_wal_short_read(&err) => {
                remove_wal_aux_file(path, WAL_SUFFIX);
                remove_wal_aux_file(path, TSHM_SUFFIX);
                Self::open_with_driver(new_default_driver(path)).await
            }
            Err(err) => Err(err),
        }
    }

    pub(super) async fn open_with_driver(driver: impl Driver) -> Result<Self> {
        let db = toasty::Db::builder()
            .models(toasty::models!(
                Session,
                Message,
                MessageEmbedding,
                MessageAttachment,
                AttachmentBlob,
                ToolCall
            ))
            .build(driver)
            .await
            .map_err(|e| DbError::Open(e.to_string()))?;
        MIGRATIONS
            .apply(&db)
            .await
            .map_err(|e| DbError::Migration(e.to_string()))?;
        let mut store = Self {
            db,
            client_id: None,
            dir_map: None,
        };
        store.ensure_session_locks().await?;
        Ok(store)
    }

    pub fn with_client_id(mut self, client_id: impl Into<Arc<str>>) -> Self {
        self.client_id = Some(client_id.into());
        self
    }

    /// Opens the shared global store in the platform data dir
    /// (`<data_dir>/data.db`): directory-session tracking is wired to
    /// `<data_dir>/session-dir.kdl`, and the workspace dir is this process's
    /// current directory. Unclaimed main sessions (orphans) are purged.
    pub async fn open_global() -> Result<Self> {
        let data_dir = shuvarie_config::data_dir()
            .map_err(|e| DbError::Open(format!("resolve data dir: {e}")))?;
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::open_global_in(&data_dir, &workspace).await
    }

    /// [`Self::open_global`] against an explicit data dir and workspace dir,
    /// so tests (and callers that know better) can pin both.
    pub async fn open_global_in(data_dir: &Path, workspace: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| DbError::Open(format!("create dir {}: {e}", data_dir.display())))?;
        let mut store = Self::open_turso(&data_dir.join(GLOBAL_DB_FILE)).await?;
        let map = SessionDirMap::load(&data_dir.join(SESSION_DIR_MAP_FILE))?;
        let workspace =
            std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let tracking = DirTracking { map, workspace };
        store.purge_orphans(&tracking).await?;
        store.dir_map = Some(tracking);
        Ok(store)
    }

    /// The session ids claimed for this process's workspace, or `None` when
    /// the store is not the shared global one (no filtering applies).
    pub(super) async fn workspace_sessions(&self) -> Result<Option<HashSet<uuid::Uuid>>> {
        Ok(self.dir_map.as_ref().map(|tracking| {
            tracking
                .map
                .sessions_for(&tracking.workspace)
                .into_iter()
                .collect()
        }))
    }

    /// Records a freshly created main session as belonging to this process's
    /// workspace (global store only).
    pub(super) fn claim_session(&self, id: uuid::Uuid) -> Result<()> {
        match &self.dir_map {
            Some(tracking) => tracking.map.claim(&tracking.workspace, id),
            None => Ok(()),
        }
    }

    /// Drops a deleted session's claim (global store only).
    pub(super) fn unclaim_session(&self, id: uuid::Uuid) -> Result<()> {
        match &self.dir_map {
            Some(tracking) => tracking.map.unclaim(id),
            None => Ok(()),
        }
    }

    /// Deletes every main session the directory-session map does not claim
    /// (skipping sessions currently in use by another instance), the worker
    /// sessions hanging off them, and the map's claims pointing at sessions
    /// that no longer exist.
    pub(super) async fn purge_orphans(&mut self, tracking: &DirTracking) -> Result<()> {
        let claimed = tracking.map.claimed_ids();
        let locked = self.locked_session_ids(now_ms()).await?;

        let mains = Session::filter(Session::fields().session_type().eq(SessionType::Main))
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;
        let workers = Session::filter(Session::fields().session_type().eq(SessionType::Worker))
            .exec(&mut self.db)
            .await
            .map_err(|e| DbError::Query(e.to_string()))?;

        let main_ids: HashSet<uuid::Uuid> = mains.iter().map(|s| s.id).collect();
        let orphan_mains: HashSet<uuid::Uuid> = mains
            .iter()
            .filter(|s| !claimed.contains(&s.id) && !locked.contains(&s.id))
            .map(|s| s.id)
            .collect();
        let orphan_workers: HashSet<uuid::Uuid> = workers
            .iter()
            .filter(|w| {
                let parent_gone = w.parent_id.is_none_or(|parent| {
                    !main_ids.contains(&parent) || orphan_mains.contains(&parent)
                });
                parent_gone && !locked.contains(&w.id)
            })
            .map(|w| w.id)
            .collect();
        let orphans = orphan_mains
            .iter()
            .chain(orphan_workers.iter())
            .copied()
            .collect::<HashSet<uuid::Uuid>>();
        for id in &orphans {
            self.purge_session_rows(*id).await?;
        }

        // Reverse hygiene: claims pointing at sessions that no longer exist
        // (including the ones just purged) go away, so they cannot resurrect
        // sessions that were deleted by other means.
        let existing: HashSet<uuid::Uuid> = mains
            .iter()
            .map(|s| s.id)
            .chain(workers.iter().map(|w| w.id))
            .filter(|id| !orphans.contains(id))
            .collect();
        tracking.map.prune_missing(&existing)
    }

    /// Removes every row of a purged session (its messages, tool calls,
    /// attachments and embeddings included) — the shared store must not
    /// accumulate garbage behind deleted session rows.
    pub(super) async fn purge_session_rows(&mut self, id: uuid::Uuid) -> Result<()> {
        for sql in [
            "DELETE FROM tool_calls WHERE session_id = ?1",
            "DELETE FROM message_attachments WHERE session_id = ?1",
            "DELETE FROM message_embeddings WHERE session_id = ?1",
            "DELETE FROM messages WHERE session_id = ?1",
            "DELETE FROM session_locks WHERE session_id = ?1",
            "DELETE FROM sessions WHERE id = ?1",
        ] {
            toasty::sql::statement(sql)
                .bind_typed(id.as_bytes().to_vec(), db::Type::Blob)
                .exec(&mut self.db)
                .await
                .map_err(|e| DbError::Query(e.to_string()))?;
        }
        self.gc_attachment_blobs().await?;
        Ok(())
    }
}

/// Whether an open failure is the WAL-short-read corruption
/// ([`WAL_SHORT_READ_ERROR`]): the `-tshm` multiprocess-WAL authority claims
/// frames the `-wal` file no longer holds, so engine-side WAL recovery alone
/// cannot open the database.
pub(super) fn is_wal_short_read(err: &DbError) -> bool {
    matches!(err, DbError::Open(msg) if msg.contains(WAL_SHORT_READ_ERROR))
}

/// Deletes the auxiliary file `<db><suffix>` (e.g. `data.db-tshm`) if it
/// exists. The main database file itself is never touched.
pub(super) fn remove_wal_aux_file(path: &Path, suffix: &str) {
    let mut aux = path.as_os_str().to_owned();
    aux.push(suffix);
    // Best effort: a missing file is fine (nothing to delete), and any real
    // failure (e.g. permissions) is ignored — the retry below then fails and
    // the original open error is surfaced to the caller.
    let _ = std::fs::remove_file(&aux);
}
