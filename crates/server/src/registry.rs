//! The host registry: which channels have a live agent loop, and who is watching.
//!
//! A channel is durable (a row); a *host* is ephemeral (a task plus a pump). The
//! registry is the only thing that knows which channels have one right now, and it is
//! deliberately in memory: "who owns this channel" used to be a table with a 30 s
//! heartbeat (`session_locks`), which existed only because several processes could
//! write the same database. One daemon owns every channel, so ownership is a map.
//!
//! Each host owns its core's event stream and fans it out to whatever views are
//! attached. That keeps the awkward part — a `Receiver` cannot have two owners — in
//! one place: the pump owns it, views are senders.
//!
//! Stopping a host is what `Shutdown` does, and it is the same thing the
//! single-process TUI did when a tab closed: send [`Command::CancelStream`], let the
//! core reach a persist point, then drop the command sender and wait. Without the
//! cancel a turn keeps streaming — and billing — with nobody to deliver to.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use shuvarie_config::{Config, Connections, TrustGrants};
use shuvarie_core::permissions::PermissionAnswer;
use shuvarie_core::permissions::Permissions;
use shuvarie_core::{Command, Event, StartupChannel};
use shuvarie_db::Store;
use shuvarie_ipc::{ChannelWire, ViewRole};
use tokio::sync::mpsc::{Sender, channel};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::pump;

/// What the pump needs to answer an ask nobody is there for.
#[derive(Clone)]
pub struct Unattended {
    /// The channel's policy: `Ask` waits for a view, `Allow`/`Deny` answer directly.
    pub approval: shuvarie_db::ApprovalPolicy,
    /// Where an answer goes. Cloned into the pump so it survives the host being removed
    /// mid-turn; a closed channel simply fails the send, which is the right outcome.
    pub commands: Sender<Command>,
}

/// Depth of the command channel into a core. Matches the single-process client, so a
/// slow consumer behaves the way it always has.
const COMMAND_BUFFER: usize = 64;
/// Depth of the event channel out of a core. The core blocks when this fills, which
/// is the backpressure that stops a slow client from growing the agent's memory.
const EVENT_BUFFER: usize = 64;
/// How long a cancelled turn gets to reach a persist point.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// One attached client's event sink.
pub struct Sink {
    pub sender: ipc_channel::ipc::IpcSender<ChannelWire>,
    pub role: ViewRole,
    /// The protocol this client negotiated, so the pump can refuse to send it a
    /// stream it could not decode.
    pub protocol: u32,
}

/// A channel with a live agent loop.
pub struct Host {
    pub channel: uuid::Uuid,
    /// The workspace the core resolves paths against.
    pub root: PathBuf,
    /// Commands into the core.
    pub commands: Sender<Command>,
    /// Attached views, by view id, with the pump as the only reader.
    sinks: Arc<Mutex<HashMap<u64, Sink>>>,
    next_view: AtomicU64,
    /// Whether a turn is streaming right now, for `Attach`'s snapshot.
    streaming: watch::Receiver<bool>,
    /// How this channel answers an ask when no controlling view is attached. Read once at
    /// spawn: the policy decides who answers, so it must be known before the first ask.
    approval: shuvarie_db::ApprovalPolicy,
    /// When a person last did something to this channel (attached, detached, sent a
    /// command). The input to quiescence, which asks "has anyone needed this agent
    /// lately?" rather than "how long since the last token?".
    last_active: std::sync::Mutex<std::time::Instant>,
    pump: JoinHandle<()>,
    core: JoinHandle<()>,
}

impl Host {
    /// Registers a view and hands back its id.
    pub async fn attach(&self, sink: Sink) -> u64 {
        let id = self.next_view.fetch_add(1, Ordering::Relaxed);
        self.sinks.lock().await.insert(id, sink);
        self.touch();
        id
    }

    /// Drops a view. Returns how many are left, so the caller can tell a `Detach`
    /// reply how many other clients are still watching.
    pub async fn detach(&self, id: u64) -> usize {
        let mut sinks = self.sinks.lock().await;
        sinks.remove(&id);
        let remaining = sinks.len();
        drop(sinks);
        self.touch();
        remaining
    }

    /// Whether a controlling view is attached.
    pub async fn control_taken(&self) -> bool {
        self.sinks
            .lock()
            .await
            .values()
            .any(|sink| sink.role.is_control())
    }

    /// How many views are attached right now.
    pub async fn view_count(&self) -> usize {
        self.sinks.lock().await.len()
    }

    /// Whether a turn is streaming.
    pub fn streaming(&self) -> bool {
        *self.streaming.borrow()
    }

    /// How this channel answers its own gates when nobody is attached.
    pub fn approval(&self) -> shuvarie_db::ApprovalPolicy {
        self.approval
    }

    /// Sends a command into the core, refusing it when the view may not type.
    ///
    /// The role check lives here rather than in the connection handler so there is
    /// one place that can be wrong, and the error is the sentence the client shows.
    pub async fn send(&self, role: ViewRole, command: Command) -> Result<(), String> {
        if !role.is_control() {
            return Err("this view is only watching; attach with control to type".to_string());
        }
        self.touch();
        self.commands
            .send(command)
            .await
            .map_err(|_| "the channel's agent is no longer running".to_string())
    }

    /// Answers a pending permission ask.
    ///
    /// The daemon does the routing rather than the core: `Command::PermissionDecide`
    /// carries only an id and an answer, and the core has no idea who sent it. Two
    /// guarantees matter here and both live in this one place:
    ///
    /// - **One answer settles the ask.** The core's pending-ask map is keyed by id and a
    ///   second answer is a no-op, so the *first* controller to answer wins and a late
    ///   answer from another view changes nothing.
    /// - **A watcher cannot answer.** Same rule as typing: an observer may not make a
    ///   security decision for a channel it does not control.
    pub async fn decide(
        &self,
        role: ViewRole,
        ask: u64,
        decision: PermissionAnswer,
    ) -> Result<(), String> {
        if !role.is_control() {
            return Err("this view is only watching; it cannot answer an ask".to_string());
        }
        self.send(role, Command::PermissionDecide { id: ask, decision })
            .await
    }

    /// Records that someone needed this channel.
    fn touch(&self) {
        if let Ok(mut last) = self.last_active.lock() {
            *last = std::time::Instant::now();
        }
    }

    /// How long since anyone attached, detached, or sent a command.
    pub fn idle_for(&self) -> std::time::Duration {
        self.last_active
            .lock()
            .map(|last| last.elapsed())
            .unwrap_or_default()
    }

    /// Stops the host: cancels any in-flight turn, lets the core reach a persist
    /// point, then drops it.
    pub async fn shutdown(self) {
        // Best effort: the core may already be gone, in which case the send fails and
        // there is nothing to cancel.
        let _ = self.commands.send(Command::CancelStream).await;
        drop(self.commands);
        if tokio::time::timeout(CANCEL_GRACE, self.core).await.is_err() {
            eprintln!(
                "server: a core for {} did not stop within the grace window; detaching it",
                self.root.display()
            );
        }
        self.pump.abort();
    }
}

/// Everything a host spawn needs that is a property of the *process*, captured
/// once. A property of the workspace is resolved per spawn from that workspace.
#[derive(Clone)]
pub struct HostSpawner {
    /// The `--config` file the daemon was started with, if any. An explicit file is a
    /// user override, so every channel reads it rather than discovering a chain.
    config_path: Option<PathBuf>,
    /// `--transient`: every channel runs on its own in-memory database.
    transient: bool,
    /// The daemon's registry, so a host's pump can report which channels are in use.
    /// `None` in a test that builds a spawner without one.
    registry: Option<Registry>,
    /// The data dir the daemon resolved at startup. Passing it down rather than
    /// re-resolving per channel is what makes a daemon's own `SHUVARIE_DATA_DIR` (or a
    /// test's temp dir) authoritative for every host it starts.
    data_dir: Option<PathBuf>,
}

impl HostSpawner {
    pub fn new(config_path: Option<PathBuf>, transient: bool, data_dir: Option<PathBuf>) -> Self {
        Self {
            config_path,
            transient,
            data_dir,
            registry: None,
        }
    }

    /// Gives the spawner the daemon's registry, so each host's pump can report which
    /// channels are in use.
    pub fn with_registry(mut self, registry: Registry) -> Self {
        self.registry = Some(registry);
        self
    }

    /// Starts a core task for `root` and the pump that fans it out.
    ///
    /// The store is the shared one: every channel in every workspace writes the same
    /// file, scoped to its own `workspace_id`, which is what makes the catalogue
    /// answer "everything that exists" instead of "what this directory contains".
    pub async fn spawn(
        &self,
        channel_id: uuid::Uuid,
        root: &PathBuf,
        grants: &TrustGrants,
        startup: StartupChannel,
        config_override: Option<PathBuf>,
        approval: shuvarie_db::ApprovalPolicy,
    ) -> Result<Host, String> {
        let root = std::fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;
        if !root.is_dir() {
            return Err(format!("{} is not a directory", root.display()));
        }
        // The client that creates a channel may name its own config file; that is the
        // user's override for *that* channel, so it wins over the daemon's.
        let config_path = config_override.or_else(|| self.config_path.clone());
        let config = match &config_path {
            Some(path) => Config::load_explicit(path),
            None => Config::load_trusted(&root, grants),
        }
        .map_err(|e| format!("config: {e}"))?;
        let scenes = Config::load_scenes(&config, &root, grants, config_path.as_deref())
            .map_err(|e| format!("scenes: {e}"))?;
        let permissions = Permissions::build(&config.permissions, &root)
            .map_err(|e| format!("permissions: {e}"))?;
        let store = if self.transient {
            Store::open_in_memory().await
        } else {
            match &self.data_dir {
                Some(data_dir) => Store::open_scoped_in(data_dir, &root, &config.db).await,
                None => Store::for_workspace(&root, &config.db).await,
            }
        }
        .map_err(|e| format!("store: {e}"))?;
        let connections = Connections::load().map_err(|e| format!("connections: {e}"))?;

        let (commands, cmd_rx) = channel::<Command>(COMMAND_BUFFER);
        let (event_tx, events) = channel::<Event>(EVENT_BUFFER);
        let core = tokio::spawn(shuvarie_core::run(
            config,
            connections,
            store,
            startup,
            config_path,
            None,
            Arc::new(permissions),
            grants.clone(),
            scenes,
            cmd_rx,
            event_tx,
        ));

        let sinks: Arc<Mutex<HashMap<u64, Sink>>> = Arc::new(Mutex::new(HashMap::new()));
        let (streaming, streaming_rx) = watch::channel(false);
        let pump = tokio::spawn(pump::run(
            events,
            sinks.clone(),
            streaming,
            self.registry.clone(),
            Unattended {
                approval,
                commands: commands.clone(),
            },
        ));
        Ok(Host {
            channel: channel_id,
            root,
            commands,
            sinks,
            next_view: AtomicU64::new(0),
            streaming: streaming_rx,
            approval,
            last_active: std::sync::Mutex::new(std::time::Instant::now()),
            pump,
            core,
        })
    }
}

/// The live hosts, by channel. Cheap to clone (an `Arc` inside).
#[derive(Clone, Default)]
pub struct Registry {
    hosts: Arc<Mutex<HashMap<uuid::Uuid, Host>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The channel ids with a live agent loop, for the picker's "in use" chip.
    pub async fn hosted_ids(&self) -> Vec<uuid::Uuid> {
        self.hosts.lock().await.keys().copied().collect()
    }

    pub async fn is_hosted(&self, channel: uuid::Uuid) -> bool {
        self.hosts.lock().await.contains_key(&channel)
    }

    pub async fn len(&self) -> usize {
        self.hosts.lock().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// The number of attached views across every host.
    pub async fn view_count(&self) -> usize {
        let mut total = 0;
        for host in self.hosts.lock().await.values() {
            total += host.view_count().await;
        }
        total
    }

    /// Registers a host. A second host for the same channel is refused rather than
    /// silently replacing the first — two agent loops on one channel is the exact bug
    /// this registry exists to prevent.
    pub async fn insert(&self, host: Host) -> Result<(), String> {
        let mut hosts = self.hosts.lock().await;
        if hosts.contains_key(&host.channel) {
            return Err(format!("channel {} is already hosted", host.channel));
        }
        hosts.insert(host.channel, host);
        Ok(())
    }

    /// Removes and returns a host, so the caller can shut it down outside the lock.
    pub async fn remove(&self, channel: uuid::Uuid) -> Option<Host> {
        self.hosts.lock().await.remove(&channel)
    }

    /// Removes every host, for shutdown.
    pub async fn drain(&self) -> Vec<Host> {
        let mut hosts = self.hosts.lock().await;
        hosts.drain().map(|(_, host)| host).collect()
    }

    /// Attaches a view to a hosted channel, returning its view id.
    pub async fn attach(&self, channel: uuid::Uuid, sink: Sink) -> Option<u64> {
        let hosts = self.hosts.lock().await;
        match hosts.get(&channel) {
            Some(host) => Some(host.attach(sink).await),
            None => None,
        }
    }

    /// Drops a view, returning how many remain (or `None` when nothing is hosted).
    pub async fn detach(&self, channel: uuid::Uuid, view: u64) -> Option<usize> {
        let hosts = self.hosts.lock().await;
        match hosts.get(&channel) {
            Some(host) => Some(host.detach(view).await),
            None => None,
        }
    }

    /// Whether a controlling view is already attached to `channel`.
    ///
    /// A channel has at most one controller: two would race each other on permission
    /// answers and title edits, and the user cannot tell which terminal is in charge.
    pub async fn control_taken(&self, channel: uuid::Uuid) -> bool {
        let hosts = self.hosts.lock().await;
        match hosts.get(&channel) {
            Some(host) => host.control_taken().await,
            None => false,
        }
    }

    /// Runs `f` against the host for `channel`, if there is one.
    ///
    /// The host stays in the map while `f` runs, so this is where attach and send
    /// belong; anything that removes the host takes it out itself.
    pub async fn with_host<R>(&self, channel: uuid::Uuid, f: impl FnOnce(&Host) -> R) -> Option<R> {
        let hosts = self.hosts.lock().await;
        hosts.get(&channel).map(f)
    }

    /// Drops every host that has been unattended and idle for `idle` — the
    /// `channels { idle-minutes }` knob.
    ///
    /// Quiescing is invisible apart from the next turn paying startup again: the
    /// channel row and every message stay, so nothing is lost. It is what keeps the
    /// daemon cheap when its channels are quiesced, which is why the *daemon* has no
    /// idle timeout of its own.
    ///
    /// A host with a view attached is never quiesced, and neither is one mid-turn: the
    /// two cases where dropping the agent would interrupt something a person can see.
    /// Returns how many were quiesced.
    pub async fn quiesce(&self, idle: std::time::Duration) -> usize {
        let mut candidates = Vec::new();
        {
            let hosts = self.hosts.lock().await;
            for (channel, host) in hosts.iter() {
                if host.view_count().await == 0 && !host.streaming() && host.idle_for() >= idle {
                    candidates.push(*channel);
                }
            }
        }
        let mut quiesced = 0;
        for channel in candidates {
            // Removed first, so a client attaching during the shutdown finds no host and
            // starts a fresh one instead of racing a closing one.
            if let Some(host) = self.remove(channel).await {
                host.shutdown().await;
                quiesced += 1;
            }
        }
        quiesced
    }
}
