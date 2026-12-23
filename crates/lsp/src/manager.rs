use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::config::LspServerSpec;
use crate::registry;
use crate::server::Server;
use crate::types::{
    DiagnosticCounts, DiagnosticEvent, DiagnosticInfo, DiagnosticMap, DiagnosticUpdate, LspStatus,
    ServerStatus,
};
use crate::util::{language_for_extension, matches_filter, to_file_url};

/// How long `start` waits for a freshly spawned server to answer `initialize`.
/// A server that never answers would otherwise hold the manager lock — and
/// every tool that needs it — for the rest of the session.
const INITIALIZE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// What [`LspManager::on_file_change`] did with an edited file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeOutcome {
    /// No server serves the file, so no diagnostics will follow.
    Unserved,
    /// A server was told about the change and is warm (it has published
    /// before): diagnostics for the new content usually publish promptly.
    Notified,
    /// A server was told about the change but is still starting or loading
    /// the workspace: a publish can take many seconds, far longer than an
    /// edit should wait for.
    Warming,
}

pub struct LspManager {
    workspace_root: PathBuf,
    enabled: bool,
    specs: BTreeMap<String, LspServerSpec>,
    servers: BTreeMap<String, Server>,
    /// Published diagnostics per server, then per workspace-relative path: what
    /// each server currently reports, so one server's counts never bleed into
    /// another's row in the sidebar.
    diagnostics: BTreeMap<String, DiagnosticMap>,
    /// How many times diagnostics have been published for each path (keyed
    /// like [`Self::diagnostics`], workspace-relative). A caller that changes a
    /// file notes the value before notifying the server and waits for it to
    /// move, which is how it tells a stale publish from a fresh one.
    publish_epochs: BTreeMap<String, u64>,
    /// Every update [`Self::pump_diagnostics`] has drained and no consumer has
    /// taken yet, for [`Self::take_updates`]. More than one caller pumps the
    /// manager — a tool waiting for the diagnostics of the file it just wrote
    /// pumps it every few milliseconds — so an update drained by one consumer
    /// must stay available to the other (the core task, which forwards them to
    /// the TUI).
    pending_updates: Vec<DiagnosticUpdate>,
    /// Servers that have published diagnostics at least once. A server that
    /// has not is still loading the workspace (indexing, a cold start can take
    /// many seconds), so an edit tool must not wait for its publish: the wait
    /// would only burn its timeout and hold up the turn.
    warm_servers: BTreeSet<String>,
    diagnostics_rx: tokio::sync::mpsc::UnboundedReceiver<DiagnosticEvent>,
    diagnostics_tx: tokio::sync::mpsc::UnboundedSender<DiagnosticEvent>,
    on_status: tokio::sync::mpsc::UnboundedSender<()>,
}

impl LspManager {
    pub fn new(
        workspace_root: PathBuf,
        enabled: bool,
        specs: BTreeMap<String, LspServerSpec>,
    ) -> Self {
        let (diag_tx, diag_rx) = tokio::sync::mpsc::unbounded_channel();
        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        Self {
            workspace_root,
            enabled,
            specs,
            servers: BTreeMap::new(),
            diagnostics: BTreeMap::new(),
            publish_epochs: BTreeMap::new(),
            pending_updates: Vec::new(),
            warm_servers: BTreeSet::new(),
            diagnostics_rx: diag_rx,
            diagnostics_tx: diag_tx,
            on_status: status_tx,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn enabled_mut(&mut self) -> &mut bool {
        &mut self.enabled
    }

    pub fn specs(&self) -> &BTreeMap<String, LspServerSpec> {
        &self.specs
    }

    pub fn has_active_servers(&self) -> bool {
        !self.servers.is_empty()
    }

    pub async fn shutdown_all(&mut self) {
        let names: Vec<String> = self.servers.keys().cloned().collect();
        for name in names {
            let _ = self.stop(&name).await;
        }
    }

    /// Drain the publishes the servers sent since the last call, updating what
    /// each server currently reports and how many publishes each path has seen.
    ///
    /// The drained updates are queued for [`Self::take_updates`] rather than
    /// handed back, because more than one caller pumps the manager: a tool
    /// waiting on the file it just edited pumps it too, and the core task's
    /// event pump has to see everything that was published regardless of who
    /// drained the channel first.
    pub async fn pump_diagnostics(&mut self) {
        while let Ok((server, uri, diags)) = self.diagnostics_rx.try_recv() {
            // Any publish proves the server is up and analyzing: later edits
            // can expect a prompt publish for their own changes.
            self.warm_servers.insert(server.clone());
            let path = uri
                .to_file_path()
                .ok()
                .and_then(|p| {
                    p.strip_prefix(&self.workspace_root)
                        .ok()
                        .map(|p| p.to_path_buf())
                })
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| uri.to_string());
            self.pending_updates.push(DiagnosticUpdate {
                path: path.clone(),
                diagnostics: diags.clone(),
            });
            let published = self.diagnostics.entry(server).or_default();
            if diags.is_empty() {
                published.remove(&path);
            } else {
                published.insert(path.clone(), diags);
            }
            *self.publish_epochs.entry(path).or_insert(0) += 1;
        }
    }

    /// Take the updates [`Self::pump_diagnostics`] queued since the last call:
    /// every publish no consumer has been told about yet. An update stays
    /// queued however often the channel is pumped, so a drain by one caller
    /// never steals it from another.
    pub fn take_updates(&mut self) -> Vec<DiagnosticUpdate> {
        std::mem::take(&mut self.pending_updates)
    }

    /// Whether [`Self::take_updates`] has anything to give.
    pub fn has_pending_updates(&self) -> bool {
        !self.pending_updates.is_empty()
    }

    /// The key diagnostics are stored under for `path`: the workspace-relative
    /// path, or the path itself when it lies outside the workspace. A relative
    /// path is resolved against the manager's workspace root, not the process
    /// directory.
    pub fn diagnostics_key(&self, path: &Path) -> String {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workspace_root.join(path)
        };
        abs.strip_prefix(&self.workspace_root)
            .unwrap_or(&abs)
            .to_string_lossy()
            .into_owned()
    }

    /// How many publishes the manager has recorded for `key` (a
    /// [`Self::diagnostics_key`]) since it was started.
    pub fn publish_epoch(&self, key: &str) -> u64 {
        self.publish_epochs.get(key).copied().unwrap_or(0)
    }

    pub fn status_snapshot(&self) -> Vec<LspStatus> {
        self.servers
            .iter()
            .map(|(name, srv)| {
                let error = srv.exit_error();
                LspStatus {
                    name: name.clone(),
                    language: srv.language.clone(),
                    status: if error.is_some() {
                        ServerStatus::Failed
                    } else {
                        ServerStatus::Running
                    },
                    diagnostics: self.counts_for(name),
                    error,
                }
            })
            .collect()
    }

    /// The severity tally of the diagnostics `name` has published, across every
    /// file it reports on.
    fn counts_for(&self, name: &str) -> DiagnosticCounts {
        self.diagnostics
            .get(name)
            .map(|published| DiagnosticCounts::count(published.values().flatten()))
            .unwrap_or_default()
    }

    /// Servers whose main loop stopped with an error since the last call,
    /// removed from the manager: a dead connection can no longer publish
    /// diagnostics, and dropping it (the child is `kill_on_drop`) lets a later
    /// file change start a fresh one.
    ///
    /// The messages are for the session's notice channel. They are not printed
    /// here — the TUI owns the terminal, and a background write would land on
    /// top of the rendered frame.
    pub fn take_exited(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        self.servers
            .retain(|_name, server| match server.exit_error() {
                Some(error) => {
                    errors.push(error);
                    false
                }
                None => true,
            });
        if !errors.is_empty() {
            let _ = self.on_status.send(());
        }
        errors
    }

    pub async fn start(&mut self, name: &str) -> Result<(), String> {
        if !self.enabled {
            return Err("LSP is disabled in config".into());
        }
        if self.servers.contains_key(name) {
            return Ok(());
        }
        let spec = self
            .specs
            .get(name)
            .ok_or_else(|| format!("no LSP server configured for language '{name}'"))?
            .clone();
        if spec.command.is_empty() {
            return Err(format!("LSP server '{name}' has an empty command"));
        }
        let bin = &spec.command[0];
        if registry::probe(bin).is_none() {
            return Err(format!(
                "LSP server '{name}': binary '{bin}' not found on PATH"
            ));
        }
        let root_uri = to_file_url(&self.workspace_root)
            .ok_or_else(|| "invalid workspace root".to_string())?;
        let server = Server::spawn(
            name.to_string(),
            name.to_string(),
            &spec.command,
            root_uri.clone(),
            self.diagnostics_tx.clone(),
        )?;
        // A server that never answers `initialize` must not hold the manager
        // (and every tool waiting on it) forever: give up, stop the child, and
        // report it so the caller can carry on without it.
        let initialized =
            tokio::time::timeout(INITIALIZE_TIMEOUT, server.initialize(root_uri)).await;
        match initialized {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                server.kill().await;
                server.main_loop.abort();
                return Err(error);
            }
            Err(_) => {
                server.kill().await;
                server.main_loop.abort();
                return Err(format!(
                    "LSP server '{name}' did not answer initialize within {}s",
                    INITIALIZE_TIMEOUT.as_secs()
                ));
            }
        }
        self.servers.insert(name.to_string(), server);
        let _ = self.on_status.send(());
        Ok(())
    }

    pub async fn stop(&mut self, name: &str) -> Result<(), String> {
        let Some(server) = self.servers.remove(name) else {
            return Ok(());
        };
        let _ = server.shutdown().await;
        server.kill().await;
        server.main_loop.abort();
        // A stopped server can publish nothing more: its diagnostics would
        // otherwise linger and keep counting toward `diagnostics_for`.
        self.diagnostics.remove(name);
        self.warm_servers.remove(name);
        let _ = self.on_status.send(());
        Ok(())
    }

    pub async fn restart(&mut self, name: &str) -> Result<(), String> {
        self.stop(name).await?;
        self.start(name).await
    }

    pub fn list(&self, all: bool, filter: Option<&str>) -> Vec<ServerListEntry> {
        let active: BTreeMap<&String, &Server> = self.servers.iter().collect();
        let mut out = Vec::new();
        if all {
            for (lang, spec) in &self.specs {
                let is_active = active.contains_key(lang);
                if let Some(f) = filter
                    && !matches_filter(lang, lang, f)
                {
                    continue;
                }
                out.push(ServerListEntry {
                    name: lang.clone(),
                    language: lang.clone(),
                    command: spec.command.clone(),
                    status: if is_active {
                        ServerListStatus::Running
                    } else {
                        ServerListStatus::Configured
                    },
                });
            }
        } else {
            for (name, srv) in &self.servers {
                if let Some(f) = filter
                    && !matches_filter(name, &srv.language, f)
                {
                    continue;
                }
                out.push(ServerListEntry {
                    name: name.clone(),
                    language: srv.language.clone(),
                    command: self
                        .specs
                        .get(name)
                        .map(|s| s.command.clone())
                        .unwrap_or_default(),
                    status: ServerListStatus::Running,
                });
            }
        }
        out
    }

    /// Tell the server serving `path` that the file now holds `content`,
    /// opening the document when the server has not been shown it yet (only
    /// opened documents get diagnostics). The returned [`FileChangeOutcome`]
    /// says whether a publish is expected promptly, whether the server that
    /// would publish it is still starting, or whether no server serves the
    /// file at all — LSP is disabled, the extension matches no configured
    /// spec, the spec opts out of auto-start and its server is not running, or
    /// the server binary is missing.
    pub async fn on_file_change(&mut self, path: &Path, content: &str) -> FileChangeOutcome {
        if !self.enabled {
            return FileChangeOutcome::Unserved;
        }
        let Some(lang) = language_for_extension(&self.specs, path) else {
            return FileChangeOutcome::Unserved;
        };
        let Some(spec) = self.specs.get(&lang).cloned() else {
            return FileChangeOutcome::Unserved;
        };
        if !self.servers.contains_key(&lang) {
            // `auto_start` governs starting a server, not notifying one the
            // user started explicitly.
            if !spec.auto_start {
                return FileChangeOutcome::Unserved;
            }
            if registry::probe(&spec.command[0]).is_none() {
                return FileChangeOutcome::Unserved;
            }
            if self.start(&lang).await.is_err() {
                return FileChangeOutcome::Unserved;
            }
        }
        let Some(server) = self.servers.get(&lang) else {
            return FileChangeOutcome::Unserved;
        };
        let Some(uri) = self.file_url(path) else {
            return FileChangeOutcome::Unserved;
        };
        server.did_open(&uri, &lang, content).await;
        if self.warm_servers.contains(&lang) {
            FileChangeOutcome::Notified
        } else {
            FileChangeOutcome::Warming
        }
    }

    /// Tell the server serving `path` that the file is gone: close the
    /// document (only when the server was shown it) and drop whatever
    /// diagnostics were published for it, queueing an empty update so the
    /// consumers clear the path too.
    pub async fn on_file_close(&mut self, path: &Path) {
        if !self.enabled {
            return;
        }
        let Some(lang) = language_for_extension(&self.specs, path) else {
            return;
        };
        let Some(server) = self.servers.get(&lang) else {
            return;
        };
        if let Some(uri) = self.file_url(path) {
            server.did_close(&uri).await;
        }
        let key = self.diagnostics_key(path);
        let mut dropped = false;
        for published in self.diagnostics.values_mut() {
            if published.remove(&key).is_some() {
                dropped = true;
            }
        }
        if dropped {
            self.pending_updates.push(DiagnosticUpdate {
                path: key,
                diagnostics: Vec::new(),
            });
        }
    }

    /// The file URL of `path`, resolving a relative path against this
    /// manager's workspace root (not the process directory, which is not this
    /// tab's workspace when several tabs run).
    fn file_url(&self, path: &Path) -> Option<async_lsp::lsp_types::Url> {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workspace_root.join(path)
        };
        async_lsp::lsp_types::Url::from_file_path(abs).ok()
    }

    pub fn diagnostics_for(&self, path: &str) -> Vec<DiagnosticInfo> {
        self.diagnostics
            .values()
            .filter_map(|published| published.get(path))
            .flatten()
            .cloned()
            .collect()
    }

    /// Open the given files with their matching LSP servers (starting the
    /// server if needed, regardless of `auto_start`) so the server publishes
    /// diagnostics for them. Returns the workspace-relative paths of the files
    /// that were opened. Files with no known language or a missing server
    /// binary are skipped.
    pub async fn analyze(&mut self, files: &[PathBuf]) -> Result<Vec<String>, String> {
        if !self.enabled {
            return Err("LSP is disabled in config".into());
        }
        let mut opened = Vec::new();
        for path in files {
            let Some(lang) = language_for_extension(&self.specs, path) else {
                continue;
            };
            let spec = match self.specs.get(&lang) {
                Some(s) => s,
                None => continue,
            };
            if spec.command.is_empty() || registry::probe(&spec.command[0]).is_none() {
                continue;
            }
            if !self.servers.contains_key(&lang) && self.start(&lang).await.is_err() {
                continue;
            }
            let Some(server) = self.servers.get(&lang) else {
                continue;
            };
            let Some(uri) = self.file_url(path) else {
                continue;
            };
            let content = match std::fs::read_to_string(path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            server.did_open(&uri, &lang, &content).await;
            let rel = path
                .strip_prefix(&self.workspace_root)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned();
            opened.push(rel);
        }
        Ok(opened)
    }
}

impl Drop for LspManager {
    fn drop(&mut self) {
        for (_, server) in std::mem::take(&mut self.servers) {
            server.main_loop.abort();
            if let Ok(mut child) = server.child.try_lock() {
                let _ = child.start_kill();
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServerListEntry {
    pub name: String,
    pub language: String,
    pub command: Vec<String>,
    pub status: ServerListStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerListStatus {
    Running,
    Configured,
}

impl ServerListStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ServerListStatus::Running => "running",
            ServerListStatus::Configured => "configured (not running)",
        }
    }
}

pub type SharedManager = Arc<Mutex<LspManager>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DiagnosticSeverity;

    fn diagnostic(severity: DiagnosticSeverity) -> DiagnosticInfo {
        DiagnosticInfo {
            line: 1,
            col: 1,
            end_line: 1,
            end_col: 2,
            severity,
            source: None,
            code: None,
            message: severity.as_str().to_string(),
        }
    }

    fn url(path: &str) -> async_lsp::lsp_types::Url {
        async_lsp::lsp_types::Url::from_file_path(format!("/ws/{path}")).expect("file url")
    }

    /// Each server's published diagnostics are tallied on their own, split by
    /// severity, and a republish with no diagnostics clears that file's tally.
    #[tokio::test]
    async fn diagnostics_are_counted_per_server_and_per_severity() {
        let mut manager = LspManager::new(PathBuf::from("/ws"), true, BTreeMap::new());
        manager
            .diagnostics_tx
            .send((
                "rust".to_string(),
                url("a.rs"),
                vec![
                    diagnostic(DiagnosticSeverity::Error),
                    diagnostic(DiagnosticSeverity::Warning),
                    diagnostic(DiagnosticSeverity::Information),
                    diagnostic(DiagnosticSeverity::Hint),
                ],
            ))
            .expect("send rust diagnostics");
        manager
            .diagnostics_tx
            .send((
                "go".to_string(),
                url("a.go"),
                vec![diagnostic(DiagnosticSeverity::Warning)],
            ))
            .expect("send go diagnostics");
        manager.pump_diagnostics().await;
        let updates = manager.take_updates();
        assert_eq!(updates.len(), 2);
        assert_eq!(
            manager.counts_for("rust"),
            DiagnosticCounts {
                errors: 1,
                warnings: 1,
                infos: 1,
                hints: 1,
            }
        );
        assert_eq!(
            manager.counts_for("go"),
            DiagnosticCounts {
                errors: 0,
                warnings: 1,
                infos: 0,
                hints: 0,
            }
        );
        assert_eq!(manager.diagnostics_for("a.rs").len(), 4);
        assert_eq!(manager.diagnostics_for("a.go").len(), 1);

        // A clean republish drops the file from the server's tally.
        manager
            .diagnostics_tx
            .send(("rust".to_string(), url("a.rs"), Vec::new()))
            .expect("send cleared diagnostics");
        manager.pump_diagnostics().await;
        assert!(manager.counts_for("rust").is_empty());
        assert!(manager.diagnostics_for("a.rs").is_empty());
        assert_eq!(manager.counts_for("go").warnings, 1);
    }

    /// A drain by one consumer (a tool waiting for the diagnostics of the file
    /// it just wrote pumps the manager every few milliseconds) must not steal
    /// the publish from the other consumer: the core task forwards whatever
    /// `take_updates` yields to the TUI.
    #[tokio::test]
    async fn an_update_survives_a_drain_by_another_consumer() {
        let mut manager = LspManager::new(PathBuf::from("/ws"), true, BTreeMap::new());
        manager
            .diagnostics_tx
            .send((
                "rust".to_string(),
                url("a.rs"),
                vec![diagnostic(DiagnosticSeverity::Error)],
            ))
            .expect("send diagnostics");

        // The waiting tool pumps for its own accounting and takes nothing.
        manager.pump_diagnostics().await;
        assert!(manager.has_pending_updates());
        assert_eq!(manager.diagnostics_for("a.rs").len(), 1);

        // The event pump still gets the update, exactly once.
        let updates = manager.take_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].path, "a.rs");
        assert_eq!(updates[0].diagnostics.len(), 1);
        assert!(!manager.has_pending_updates());
        assert!(manager.take_updates().is_empty());

        // Pumping with nothing queued leaves the queue empty.
        manager.pump_diagnostics().await;
        assert!(manager.take_updates().is_empty());
    }

    /// The fake server example built by `cargo test --all-targets`; a missing
    /// path (unusual profile or target layout) skips the test instead of
    /// failing it.
    fn fake_server() -> Option<String> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/debug/examples/fake-lsp-server"
        );
        std::path::Path::new(path)
            .exists()
            .then(|| path.to_string())
    }

    async fn wait_for_epoch(manager: &mut LspManager, key: &str, after: u64) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            manager.pump_diagnostics().await;
            if manager.publish_epoch(key) > after {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no diagnostics published for {key}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// An edited file is opened with the server (a server says nothing about
    /// a document it has never been shown) and the publish comes back through
    /// the manager's pump, moving the epoch a waiting edit polls.
    #[tokio::test]
    async fn on_file_change_opens_the_document_and_publishes_diagnostics() {
        let Some(bin) = fake_server() else {
            // The example binary is built by `cargo test --all-targets`;
            // without it there is nothing to spawn.
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let mut specs = BTreeMap::new();
        specs.insert(
            "fake".to_string(),
            LspServerSpec {
                command: vec![bin],
                extensions: vec![".fake".into()],
                auto_start: true,
                root_markers: Vec::new(),
            },
        );
        let mut manager = LspManager::new(root.clone(), true, specs);
        std::fs::write(root.join("a.fake"), "BROKEN\n").expect("write file");

        // The server is auto-started by the first change, so it is not warm
        // yet: a publish may be a whole workspace indexing away.
        assert!(
            matches!(
                manager
                    .on_file_change(Path::new("a.fake"), "clean\nBROKEN\n")
                    .await,
                FileChangeOutcome::Warming
            ),
            "a freshly started server is still warming"
        );
        let key = manager.diagnostics_key(Path::new("a.fake"));
        assert_eq!(key, "a.fake", "keyed relative to the workspace root");
        wait_for_epoch(&mut manager, &key, 0).await;
        let diags = manager.diagnostics_for(&key);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diags[0].line, 2, "one-based line of the BROKEN line");
        assert_eq!(diags[0].message, "found BROKEN");

        // A clean rewrite republishes an empty set: the epoch moves and the
        // file drops out of the map. The server has published, so it is warm
        // and the next edit can expect its own publish promptly.
        assert_eq!(
            manager.on_file_change(Path::new("a.fake"), "clean\n").await,
            FileChangeOutcome::Notified,
            "a server that has published is warm"
        );
        wait_for_epoch(&mut manager, &key, 1).await;
        assert!(manager.diagnostics_for(&key).is_empty());
    }

    /// Closing a file the server was shown drops its published diagnostics and
    /// queues an empty update, so a deleted file does not keep showing stale
    /// diagnostics.
    #[tokio::test]
    async fn closing_a_file_drops_its_diagnostics() {
        let Some(bin) = fake_server() else {
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let mut specs = BTreeMap::new();
        specs.insert(
            "fake".to_string(),
            LspServerSpec {
                command: vec![bin],
                extensions: vec![".fake".into()],
                auto_start: true,
                root_markers: Vec::new(),
            },
        );
        let mut manager = LspManager::new(root.clone(), true, specs);
        std::fs::write(root.join("a.fake"), "BROKEN\n").expect("write file");
        manager
            .on_file_change(Path::new("a.fake"), "clean\nBROKEN\n")
            .await;
        let key = manager.diagnostics_key(Path::new("a.fake"));
        wait_for_epoch(&mut manager, &key, 0).await;
        assert_eq!(manager.diagnostics_for(&key).len(), 1);
        let _ = manager.take_updates();

        manager.on_file_close(Path::new("a.fake")).await;

        assert!(manager.diagnostics_for(&key).is_empty());
        let updates = manager.take_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].path, key);
        assert!(updates[0].diagnostics.is_empty());
    }

    /// No server serves the file when LSP is off: `on_file_change` reports it
    /// so an edit tool knows there is nothing to wait for.
    #[tokio::test]
    async fn on_file_change_reports_no_server_when_disabled() {
        let mut manager = LspManager::new(PathBuf::from("/ws"), false, BTreeMap::new());
        assert_eq!(
            manager
                .on_file_change(Path::new("a.rs"), "fn main() {}")
                .await,
            FileChangeOutcome::Unserved
        );
    }
}
