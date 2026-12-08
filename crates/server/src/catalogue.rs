//! The catalogue: what exists, in the one database.
//!
//! The catalogue answers the control plane's questions about the durable side of
//! the system — which workspaces exist, which channels they hold, what is being
//! hosted right now — and it is the only place that translates database rows into
//! wire types.
//!
//! One unscoped [`Store`] serves every workspace. That is the whole point of the
//! global store: with one database per workspace there were as many answers to
//! "what channels exist" as there were directories, and the server needs exactly
//! one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use shuvarie_db::Store;
use shuvarie_ipc::{ChannelEntry, WorkspaceEntry};
use tokio::sync::Mutex;

use crate::registry::Registry;

/// The durable catalogue, plus the live registry it decorates results from.
#[derive(Clone)]
pub struct Catalogue {
    store: Arc<Mutex<Store>>,
    registry: Registry,
}

/// Which channels a listing should return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every channel in every workspace.
    All,
    /// Only the channels of one workspace root.
    Workspace(PathBuf),
}

impl Catalogue {
    pub fn new(store: Store, registry: Registry) -> Self {
        Self {
            store: Arc::new(Mutex::new(store)),
            registry,
        }
    }

    /// The channels in `scope`, newest first, each marked hosted or not.
    pub async fn channels(&self, scope: &Scope) -> Result<Vec<ChannelEntry>, String> {
        let hosted: std::collections::HashSet<_> =
            self.registry.hosted_ids().await.into_iter().collect();
        let mut store = self.store.lock().await;
        let summaries = store
            .list_channels()
            .await
            .map_err(|e| format!("catalogue: {e}"))?;
        let paths: std::collections::HashMap<_, _> =
            workspace_paths(&mut store).await?.into_iter().collect();

        // A scoped listing compares canonicalized roots, because that is how the
        // workspace row stored its path: a client reaching a project through a
        // symlink must not get an empty list.
        let wanted = match scope {
            Scope::All => None,
            Scope::Workspace(root) => {
                Some(std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()))
            }
        };

        Ok(summaries
            .into_iter()
            .filter_map(|summary| {
                let workspace = paths.get(&summary.id).cloned().unwrap_or_default();
                if let Some(wanted) = &wanted
                    && workspace != *wanted
                {
                    return None;
                }
                Some(entry(summary, workspace, &hosted))
            })
            .collect())
    }

    /// The workspaces that hold at least one channel, newest activity first.
    pub async fn workspaces(&self) -> Result<Vec<WorkspaceEntry>, String> {
        let mut store = self.store.lock().await;
        let workspaces = store
            .list_workspaces()
            .await
            .map_err(|e| format!("catalogue: {e}"))?;
        Ok(workspaces
            .into_iter()
            .map(|workspace| WorkspaceEntry {
                id: workspace.id,
                path: PathBuf::from(&workspace.path),
                name: workspace.name,
                last_used_at_ms: workspace.last_used_at.as_millisecond(),
                channel_count: workspace.channel_count,
            })
            .collect())
    }

    /// One channel, for a `Created` reply.
    pub async fn channel(&self, id: uuid::Uuid) -> Result<Option<ChannelEntry>, String> {
        let hosted = self.registry.is_hosted(id).await;
        let mut store = self.store.lock().await;
        let Ok(stored) = store.load_channel(id).await else {
            return Ok(None);
        };
        let paths = workspace_paths(&mut store).await?;
        let workspace = paths.get(&id).cloned().unwrap_or_default();
        Ok(Some(ChannelEntry {
            id: stored.id,
            name: shuvarie_db::channel_name(stored.id),
            title: stored.title,
            workspace,
            kind: "root".to_string(),
            approval: "ask".to_string(),
            updated_at_ms: stored.updated_at.as_millisecond(),
            message_count: stored.messages.len() as u64,
            hosted,
        }))
    }

    /// Creates a channel in the workspace at `root`, returning its id.
    ///
    /// The workspace row is created on first sight, so a client can name a directory
    /// the server has never seen and get a channel in it.
    pub async fn create(&self, root: &Path, title: &str) -> Result<uuid::Uuid, String> {
        let mut store = self.store.lock().await;
        let workspace = store
            .workspace_for(root)
            .await
            .map_err(|e| format!("workspace: {e}"))?;
        store
            .create_channel_in(workspace, title, None, None, None)
            .await
            .map_err(|e| format!("create channel: {e}"))
    }

    /// Deletes a channel and everything hanging off it.
    pub async fn delete(&self, id: uuid::Uuid) -> Result<(), String> {
        let mut store = self.store.lock().await;
        store
            .delete_channel(id)
            .await
            .map_err(|e| format!("delete channel: {e}"))
    }

    /// The store, for the few callers that need more than the catalogue's shape
    /// (import and export, which the CLI drives).
    pub async fn store(&self) -> tokio::sync::MutexGuard<'_, Store> {
        self.store.lock().await
    }
}

/// Each listed channel's workspace path, from the channel rows themselves.
///
/// A second query rather than a join: `list_channels` already returns summaries and
/// this keeps the store's API unchanged, at one extra pass over a few hundred rows.
async fn workspace_paths(
    store: &mut Store,
) -> Result<std::collections::HashMap<uuid::Uuid, PathBuf>, String> {
    let rows = store
        .channel_workspace_paths()
        .await
        .map_err(|e| format!("catalogue: {e}"))?;
    Ok(rows
        .into_iter()
        .map(|(channel, path)| (channel, PathBuf::from(path)))
        .collect())
}

fn entry(
    summary: shuvarie_db::ChannelSummary,
    workspace: PathBuf,
    hosted: &std::collections::HashSet<uuid::Uuid>,
) -> ChannelEntry {
    ChannelEntry {
        id: summary.id,
        name: shuvarie_db::channel_name(summary.id),
        title: summary.title,
        workspace,
        kind: "root".to_string(),
        approval: "ask".to_string(),
        updated_at_ms: summary.updated_at_epoch_ms,
        message_count: summary.message_count,
        hosted: hosted.contains(&summary.id),
    }
}
