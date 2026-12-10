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

/// A freshly created channel, with the project it actually landed in.
///
/// The workspace comes back rather than being assumed from the request: a child channel
/// inherits its parent's project, which need not be the one the client named.
pub struct Created {
    pub id: uuid::Uuid,
    pub workspace: PathBuf,
}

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
    ///
    /// Child channels are included: the picker groups them under their parent, and
    /// `/send` has to be able to address one by handle. Filtering them out here would
    /// make a worker conversation unreachable by name.
    pub async fn channels(&self, scope: &Scope) -> Result<Vec<ChannelEntry>, String> {
        let hosted: std::collections::HashSet<_> =
            self.registry.hosted_ids().await.into_iter().collect();
        let mut store = self.store.lock().await;
        let rows = store
            .catalogue_channels()
            .await
            .map_err(|e| format!("catalogue: {e}"))?;

        // A scoped listing compares canonicalized roots, because that is how the
        // workspace row stored its path: a client reaching a project through a
        // symlink must not get an empty list.
        let wanted = match scope {
            Scope::All => None,
            Scope::Workspace(root) => {
                Some(std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()))
            }
        };

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let workspace = row.workspace.clone().unwrap_or_default();
                if let Some(wanted) = &wanted
                    && workspace != *wanted
                {
                    return None;
                }
                Some(entry(row, &hosted))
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
        // Through the same query as the listing, so a `Created` reply cannot drift from
        // what the picker will show a moment later — same fields, same conversions.
        let rows = store
            .catalogue_channels()
            .await
            .map_err(|e| format!("catalogue: {e}"))?;
        Ok(rows
            .into_iter()
            .find(|row| row.id == id)
            .map(|row| entry(row, &[id].into_iter().filter(|_| hosted).collect())))
    }

    /// Creates a channel in the workspace at `root`, returning its id.
    ///
    /// The workspace row is created on first sight, so a client can name a directory
    /// the server has never seen and get a channel in it.
    pub async fn create(&self, root: &Path, title: &str) -> Result<uuid::Uuid, String> {
        self.create_with(root, title, shuvarie_db::ApprovalPolicy::Ask, None)
            .await
            .map(|created| created.id)
    }

    /// Creates a channel under an explicit approval policy.
    ///
    /// The policy is how the channel answers its own gates when no client is attached: a
    /// channel created to run unattended (a worker, or one a script opens) needs `Allow`
    /// or `Deny` rather than an ask nobody will answer.
    pub async fn create_with(
        &self,
        root: &Path,
        title: &str,
        approval: shuvarie_db::ApprovalPolicy,
        parent: Option<uuid::Uuid>,
    ) -> Result<Created, String> {
        let mut store = self.store.lock().await;
        if let Some(parent) = parent {
            // A child inherits its parent's project: it is the same work, one level down.
            let Some((workspace, path, _policy)) = store
                .channel_placement(parent)
                .await
                .map_err(|e| format!("parent channel: {e}"))?
            else {
                return Err(format!("no channel {parent} to create a child of"));
            };
            let id = store
                .create_worker_channel_in(workspace, title, None, None, parent, approval)
                .await
                .map_err(|e| format!("create child channel: {e}"))?;
            return Ok(Created {
                id,
                workspace: path,
            });
        }
        let workspace = store
            .workspace_for(root)
            .await
            .map_err(|e| format!("workspace: {e}"))?;
        let id = store
            .create_channel_in(workspace, title, None, None, None, approval)
            .await
            .map_err(|e| format!("create channel: {e}"))?;
        Ok(Created {
            id,
            workspace: root.to_path_buf(),
        })
    }

    /// Creates a child channel of `parent`, inheriting its workspace and approval policy.
    ///
    /// Inheritance is deliberate: a worker spawning a worker must not be able to widen its
    /// own permission gate, so the parent's policy (and project) is the default and
    /// `approval` only exists to *narrow* it.
    pub async fn create_child(
        &self,
        parent: uuid::Uuid,
        title: &str,
        approval: Option<shuvarie_db::ApprovalPolicy>,
    ) -> Result<uuid::Uuid, String> {
        let mut store = self.store.lock().await;
        let Some((workspace, _path, inherited)) = store
            .channel_placement(parent)
            .await
            .map_err(|e| format!("parent channel: {e}"))?
        else {
            return Err(format!("no channel {parent} to create a child of"));
        };
        // `Ask` is the most restrictive interactive policy and `Deny` the most restrictive
        // unattended one, so a child may only move towards `Deny` on its own.
        let approval = match approval {
            Some(shuvarie_db::ApprovalPolicy::Deny) => shuvarie_db::ApprovalPolicy::Deny,
            _ => inherited,
        };
        store
            .create_worker_channel_in(workspace, title, None, None, parent, approval)
            .await
            .map_err(|e| format!("create child channel: {e}"))
    }

    /// A channel's approval policy, for the daemon to carry into its host.
    /// Records this client's strip order.
    pub async fn set_strip(&self, channels: &[uuid::Uuid]) -> Result<(), String> {
        let mut store = self.store.lock().await;
        store
            .set_strip(channels)
            .await
            .map_err(|e| format!("strip: {e}"))
    }

    /// This client's strip order, as channel ids.
    /// This client's stored scroll for one channel, or "at the bottom".
    pub async fn scroll_of(
        &self,
        channel: uuid::Uuid,
    ) -> Result<shuvarie_db::StoredScroll, String> {
        let mut store = self.store.lock().await;
        store
            .view_scroll(channel)
            .await
            .map_err(|e| format!("scroll: {e}"))
    }

    pub async fn strip(&self) -> Result<Vec<uuid::Uuid>, String> {
        let mut store = self.store.lock().await;
        store
            .channel_views()
            .await
            .map(|views| views.into_iter().map(|(channel, _)| channel).collect())
            .map_err(|e| format!("strip: {e}"))
    }

    pub async fn approval_of(
        &self,
        channel: uuid::Uuid,
    ) -> Result<shuvarie_db::ApprovalPolicy, String> {
        let mut store = self.store.lock().await;
        store
            .approval_of(channel)
            .await
            .map_err(|e| format!("approval: {e}"))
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

    /// Restores a channel from a checked-in `ChannelFile`.
    ///
    /// The user-facing import: a channel whose id is already taken lands under a fresh
    /// one rather than being refused. `migrate` wants the opposite
    /// (`import_channel_if_absent`), which is why the store offers both.
    pub async fn import(&self, file: &shuvarie_db::ChannelFile) -> Result<uuid::Uuid, String> {
        let mut store = self.store.lock().await;
        store
            .import_channel(file)
            .await
            .map_err(|e| format!("import: {e}"))
    }

    /// Writes a channel to `dest` (or a default name in `dest`'s directory).
    ///
    /// The blob hydration happens here because the bytes live in the store: a client
    /// cannot assemble the file without the attachment contents.
    pub async fn export(
        &self,
        channel: Option<uuid::Uuid>,
        dest: Option<&Path>,
    ) -> Result<(uuid::Uuid, PathBuf), String> {
        let mut store = self.store.lock().await;
        let stored = match channel {
            Some(id) => store
                .load_channel(id)
                .await
                .map_err(|e| format!("channel {id}: {e}"))?,
            None => store
                .most_recent_channel()
                .await
                .map_err(|e| format!("most recent channel: {e}"))?
                .ok_or_else(|| "no channels to export in this workspace".to_string())?,
        };
        let path = shuvarie_db::channel_file::resolve_export_path(dest, stored.id);
        let mut file = shuvarie_db::ChannelFile::from_stored(&stored);
        store
            .hydrate_attachment_blobs(&mut file)
            .await
            .map_err(|e| format!("attachments: {e}"))?;
        file.write_json(&path)
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        Ok((stored.id, path))
    }

    /// Deletes the channels of workspaces whose directory has gone.
    pub async fn vacuum(&self) -> Result<usize, String> {
        let mut store = self.store.lock().await;
        store.vacuum().await.map_err(|e| format!("vacuum: {e}"))
    }

    /// How many channels [`vacuum`](Self::vacuum) would remove.
    ///
    /// Counted through the same filter `vacuum` uses, so the number a `--dry-run` prints
    /// is the number the real run deletes — a preview that disagrees with its action is
    /// worse than no preview.
    pub async fn vacuum_candidates(&self) -> Result<usize, String> {
        let mut store = self.store.lock().await;
        store
            .vacuum_candidates()
            .await
            .map_err(|e| format!("vacuum: {e}"))
    }
}

fn entry(
    row: shuvarie_db::CatalogueChannel,
    hosted: &std::collections::HashSet<uuid::Uuid>,
) -> ChannelEntry {
    ChannelEntry {
        id: row.id,
        name: row.name,
        title: row.title,
        workspace: row.workspace.unwrap_or_default(),
        parent_id: row.parent_id,
        kind: match row.kind {
            shuvarie_db::ChannelKind::Root => "root",
            shuvarie_db::ChannelKind::Worker => "worker",
        }
        .to_string(),
        approval: row.approval.as_str().to_string(),
        updated_at_ms: row.updated_at_ms,
        message_count: row.message_count,
        hosted: hosted.contains(&row.id),
    }
}
