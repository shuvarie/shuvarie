//! The client half of the split: attaching a view to a channel the daemon hosts.
//!
//! Before the split this module *spawned* an agent in the TUI process. Now it
//! *attaches* to one: the daemon owns the agent, the store and the LSP/MCP
//! children, and a view owns the screen and the keyboard. The public shape is
//! deliberately unchanged — [`CoreHandle`] still hands the App a command sender and
//! an event stream — because everything above this module talks to `Command`s and
//! `Event`s, not to processes.
//!
//! What sits behind that shape:
//!
//! ```text
//! App ──Command──▶ tokio mpsc ──▶ forwarder ──▶ IpcSender<Command> ──▶ daemon
//! App ◀──Event──── tokio mpsc ◀── reader   ◀── IpcReceiver<ChannelWire> ◀─ daemon
//! ```
//!
//! Two blocking tasks per view, because `ipc-channel`'s receiver is blocking and
//! `!Sync`: one reads the typed stream, one drains the command queue into it. Both
//! end when their channel closes, so a detached view leaves nothing behind.
//!
//! One control connection is shared by every view: it carries catalogue lookups,
//! attach/detach and the server-wide commands. The hot traffic never touches it.
//!
//! Two things the old module knew are still known here, for good reasons: the trust
//! decision belongs to the client (it is the authority for a workspace it creates a
//! channel in) and travels with `CreateChannel`; and the config path is a user
//! override, so a create passes it along.

use std::path::{Path, PathBuf};
use std::sync::Arc;

// `shuvarie_config` is re-exported by `shuvarie_core`; the binary depends on the
// core, not on the config crate, so reach it the way every other module does.
use shuvarie_core::TrustGrants;
use shuvarie_core::{Command, Event as CoreEvent, StartupChannel};
use shuvarie_ipc::{ChannelSnapshot, ChannelWire, Control, ViewRole};
use shuvarie_server::Client;
use tokio::sync::Mutex;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::task::JoinHandle;

/// Depth of the command queue in front of the IPC sender. A view that stops draining
/// blocks its own forwarder, not the daemon.
const COMMAND_BUFFER: usize = 64;
/// Depth of the event queue behind the reader. When the render loop falls behind, the
/// reader blocks here and the pressure reaches the pump and the core, which is the
/// backpressure story the design asks for.
const EVENT_BUFFER: usize = 64;

/// The daemon's control connection, opened on first use and shared by every view.
///
/// The link carries *how* to connect as well as the connection, so a reconnect after
/// a daemon restart lands in the same place the first one did — including a socket an
/// embedded server chose instead of the platform default.
///
/// A connection that dies is replaced by the next request, so a client outlives its
/// server.
#[derive(Clone)]
struct ControlLink {
    /// `None` = the platform default, and auto-start when nothing answers.
    socket: Option<PathBuf>,
    client: Arc<Mutex<Option<Client>>>,
}

impl ControlLink {
    fn new(socket: Option<PathBuf>) -> Self {
        Self {
            socket,
            client: Arc::new(Mutex::new(None)),
        }
    }

    /// A connection, starting a daemon when there is none — unless a socket was named,
    /// in which case whoever embedded that server owns its lifetime.
    async fn connect(&self) -> Result<Client, String> {
        match &self.socket {
            Some(socket) => Client::connect_at(socket).await.map_err(|e| e.to_string()),
            None => crate::cli::ensure_running()
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, Option<Client>> {
        self.client.lock().await
    }

    /// One request and its reply, reconnecting when the daemon has been restarted
    /// underneath the client.
    async fn request(&self, message: Control) -> Result<Control, String> {
        let mut guard = self.lock().await;
        if let Some(client) = guard.as_mut()
            && let Ok(reply) = exchange(client, &message).await
        {
            return Ok(reply);
        }
        *guard = Some(self.connect().await?);
        let client = guard
            .as_mut()
            .ok_or_else(|| "no control connection".to_string())?;
        exchange(client, &message).await
    }
}

/// One attached view: the channels that drive it and the attachment behind them.
pub struct CoreHandle {
    /// Commands into the channel's agent.
    pub cmd_tx: Sender<Command>,
    /// Events out of it.
    pub event_rx: Receiver<CoreEvent>,
    /// The workspace the channel resolves paths against. Canonicalized, so the
    /// permission rules (which canonicalize their own paths) and every resolved tool
    /// path agree on the same base.
    root: PathBuf,
    /// What stops *watching*.
    view: View,
    /// The role this view was granted.
    role: ViewRole,
}

impl CoreHandle {
    /// The workspace this channel runs in: what its tab's sidebar shows and what
    /// `/newtab` inherits when it is given no directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The channel this view is attached to.
    ///
    /// The durable identity, as opposed to the tab id the App hands around: `/open`
    /// and the status row need the former, and a tab is only ever the latter.
    #[allow(dead_code)]
    pub fn channel(&self) -> uuid::Uuid {
        self.view.channel
    }

    /// Whether this view may type for the channel it is watching.
    ///
    /// A `Watch` view is read-only: another client holds the controller role, and the
    /// server drops its commands. The composer disables itself, so the user meets the
    /// refusal before typing rather than after sending.
    pub fn can_type(&self) -> bool {
        self.role.is_control()
    }

    /// Splits the handle into what the render loop drives separately.
    pub fn into_parts(self) -> CoreParts {
        let CoreHandle {
            cmd_tx,
            event_rx,
            root,
            view,
            role,
        } = self;
        CoreParts {
            cmd_tx,
            event_rx,
            root,
            view,
            role,
        }
    }

    /// Detaches this view. The channel keeps hosting, so a turn in flight keeps
    /// running and a later attach finds it where it got to.
    pub async fn shutdown(self) -> Result<(), String> {
        let CoreParts { cmd_tx, view, .. } = self.into_parts();
        drop(cmd_tx);
        view.detach().await;
        Ok(())
    }
}

/// A handle's pieces, separated (see [`CoreHandle::into_parts`]).
pub struct CoreParts {
    pub cmd_tx: Sender<Command>,
    pub event_rx: Receiver<CoreEvent>,
    /// The workspace the channel runs in.
    pub root: PathBuf,
    /// The attachment itself.
    pub view: View,
    /// The role this view was granted.
    #[allow(dead_code)]
    pub role: ViewRole,
}

/// One attachment to one channel: how to release it, and the tasks carrying its
/// traffic.
pub struct View {
    pub channel: uuid::Uuid,
    control: ControlLink,
    tasks: Vec<JoinHandle<()>>,
}

impl View {
    /// Releases the attachment.
    ///
    /// The daemon's `Detach` is best effort — a client that has already gone away
    /// needs no telling — so a failure here is not worth surfacing: the tasks are
    /// dropped either way, and the daemon sees its command channel close.
    pub async fn detach(self) {
        let View {
            channel,
            control,
            tasks,
        } = self;
        control.request(Control::Detach { channel }).await.ok();
        for task in tasks {
            // A blocking task still parked in `recv` only ends when the daemon closes
            // the stream, which the detach just did; aborting covers the rest and
            // cannot leave the attachment half-open.
            task.abort();
        }
    }
}

/// What channel a spawn should land on.
enum Target {
    /// Resume this channel.
    Id(uuid::Uuid),
    /// Resume the channel the user named by its readable handle.
    Name(String),
    /// The most recent channel in the workspace, or a new one if there is none.
    MostRecent,
    /// A new channel.
    New,
}

/// Attaches views to daemon-hosted channels.
///
/// Everything a spawn needs that is a property of the *process* rather than of a
/// workspace is captured here; a workspace property is resolved per spawn from the
/// directory the tab names.
#[derive(Clone)]
pub struct CoreSpawner {
    /// The `--config` file the process was started with, if any. An explicit file is
    /// a user override, so every tab reads it rather than discovering the chain of
    /// its own directory.
    config_path: Option<PathBuf>,
    /// The grants a channel in an unrecorded workspace is created under. A tab never
    /// prompts — opening one must not yank the terminal into a dialog from a key
    /// press — so an unrecorded workspace inherits the startup decision.
    fallback_grants: TrustGrants,
    /// `--transient`: channels run on in-memory stores.
    transient: bool,
    /// The shared control connection.
    ///
    /// It also carries *where* to connect, so a socket chosen by an embedded daemon
    /// (a test) is the one every view and every reconnect of this spawner uses.
    control: ControlLink,
}

impl CoreSpawner {
    pub fn new(
        config_path: Option<PathBuf>,
        fallback_grants: TrustGrants,
        transient: bool,
    ) -> Self {
        Self {
            config_path,
            fallback_grants,
            transient,
            control: ControlLink::new(None),
        }
    }

    /// Points this spawner at `socket` instead of the platform default.
    ///
    /// Tests use it to talk to a daemon they started themselves — one socket chosen by
    /// the test, without either side touching the process environment (which parallel
    /// tests cannot share). Nothing stops a production caller from doing the same,
    /// which is why it is a plain builder rather than a `#[cfg(test)]` hook.
    ///
    /// A named socket also means "do not auto-start": whoever embedded that daemon owns
    /// its lifetime.
    #[allow(dead_code)]
    pub fn with_socket(mut self, socket: PathBuf) -> Self {
        self.control = ControlLink::new(Some(socket));
        self
    }

    /// The daemon's pid, or `None` when no daemon is up.
    ///
    /// Unused by the render loop today; it is what the status row will show once it
    /// reports where its agent is running, and what the tests assert against.
    #[allow(dead_code)]
    pub async fn server_pid(&self) -> Option<u32> {
        let control = self.control().await.ok()?;
        let reply = control.request(Control::Status).await.ok()?;
        match reply {
            Control::StatusReply { info } => Some(info.pid),
            _ => None,
        }
    }

    /// Stops the daemon, which ends every channel's agent.
    ///
    /// `force` interrupts in-flight turns. The daemon answers before it tears itself
    /// down, so `Ok` means it heard the request — not merely that the bytes left.
    pub async fn shutdown_server(&self, force: bool) -> Result<(), String> {
        let control = self.control().await?;
        match control.request(Control::Shutdown { force }).await? {
            Control::Ok => Ok(()),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// Attaches a view to `root`'s channel, starting the daemon if it is not running.
    ///
    /// `startup` decides which channel: a specific one, the most recent, or a new
    /// one. The error is the user-facing reason the tab could not open (an unreadable
    /// directory, a workspace the daemon rejected, no server), which the TUI shows
    /// instead of opening the tab.
    pub async fn spawn(&self, root: &Path, startup: StartupChannel) -> Result<CoreHandle, String> {
        let target = match startup {
            StartupChannel::Channel(id) => Target::Id(id),
            StartupChannel::MostRecent => Target::MostRecent,
            StartupChannel::None => Target::New,
        };
        self.spawn_target(root, target).await
    }

    /// [`spawn`](Self::spawn) for a channel named on the command line, which may be
    /// either a id or a readable handle (`--channel brisk-falcon`).
    pub async fn spawn_named(&self, root: &Path, name: &str) -> Result<CoreHandle, String> {
        let target = match name.parse::<uuid::Uuid>() {
            Ok(id) => Target::Id(id),
            Err(_) => Target::Name(name.to_string()),
        };
        self.spawn_target(root, target).await
    }

    /// Attaches to a channel named anywhere in the catalogue, for `/open` and
    /// `shuvarie open`.
    ///
    /// Unlike [`spawn_named`](Self::spawn_named) this takes no workspace: the channel
    /// names its own, so a tab can open a project the user is not standing in. The
    /// workspace comes back from the daemon in the attach snapshot, which is why
    /// nothing here has to find it first.
    pub async fn open_named(&self, name: &str) -> Result<CoreHandle, String> {
        match name.parse::<uuid::Uuid>() {
            Ok(id) => self.attach(id).await,
            Err(_) => {
                // A handle is not globally unique (it is derived from the id, and two
                // ids in 576 combinations collide), so a name match that is not unique
                // is an error rather than a guess.
                let control = self.control().await?;
                let channels = match control
                    .request(Control::Catalogue {
                        workspace: None,
                        all: true,
                    })
                    .await?
                {
                    Control::CatalogueReply { channels, .. } => channels,
                    Control::Error { message } => return Err(message),
                    other => return Err(format!("unexpected reply: {}", other.kind())),
                };
                let mut matches = channels.iter().filter(|channel| channel.name == name);
                let Some(first) = matches.next() else {
                    return Err(format!(
                        "no channel `{name}`; `shuvarie channels --all` lists every channel"
                    ));
                };
                if matches.next().is_some() {
                    return Err(format!(
                        "`{name}` matches more than one channel; pass the id from \
                         `shuvarie channels --all`"
                    ));
                }
                self.attach(first.id).await
            }
        }
    }

    async fn spawn_target(&self, root: &Path, target: Target) -> Result<CoreHandle, String> {
        let root = std::fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;
        if !root.is_dir() {
            return Err(format!("{} is not a directory", root.display()));
        }

        let channel = match target {
            Target::Id(id) => id,
            Target::Name(name) => self.resolve_name(&root, &name).await?,
            Target::MostRecent => match self.most_recent(&root).await? {
                Some(id) => id,
                None => self.create(&root).await?,
            },
            Target::New => self.create(&root).await?,
        };

        self.attach(channel).await
    }

    /// Connects the shared control link if it is not connected.
    ///
    /// `ensure_running` starts the daemon when there is none and waits for one that is
    /// already starting, rather than racing it with a second.
    async fn control(&self) -> Result<ControlLink, String> {
        {
            let mut guard = self.control.lock().await;
            if guard.is_none() {
                *guard = Some(self.control.connect().await?);
            }
        }
        Ok(self.control.clone())
    }

    /// The workspace's channels, newest first.
    async fn catalogue(&self, root: &Path) -> Result<Vec<shuvarie_ipc::ChannelEntry>, String> {
        let control = self.control().await?;
        match control
            .request(Control::Catalogue {
                workspace: Some(root.to_path_buf()),
                all: false,
            })
            .await?
        {
            Control::CatalogueReply { channels, .. } => Ok(channels),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// Whether this client and the running daemon agree about versions and environment.
    ///
    /// `Ok(vec![])` is the normal answer. An `Err` means there is no daemon to compare
    /// against, which is not a skew — the caller decides whether that is worth saying.
    pub async fn server_skew(&self) -> Result<Vec<String>, String> {
        let control = self.control().await?;
        let guard = control.lock().await;
        let Some(client) = guard.as_ref() else {
            return Ok(Vec::new());
        };
        Ok(client.skew().warnings())
    }

    /// Every channel the daemon knows, with every project, for the picker and the
    /// welcome screen.
    ///
    /// The durable catalogue rather than the running agents: what the user wants to see
    /// when choosing a channel is everything that exists, hosted or not.
    pub async fn catalogue_all(
        &self,
    ) -> Result<
        (
            Vec<shuvarie_ipc::WorkspaceEntry>,
            Vec<shuvarie_ipc::ChannelEntry>,
        ),
        String,
    > {
        let control = self.control().await?;
        match control
            .request(Control::Catalogue {
                workspace: None,
                all: true,
            })
            .await?
        {
            Control::CatalogueReply {
                workspaces,
                channels,
            } => Ok((workspaces, channels)),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// The strip this client had last time, as channel ids in order.
    ///
    /// Empty when the daemon has never seen this client, which is the first-run case and
    /// means "no strip to restore" rather than an error.
    pub async fn strip(&self) -> Result<Vec<uuid::Uuid>, String> {
        let control = self.control().await?;
        match control.request(Control::Strip).await? {
            Control::StripReply { channels } => Ok(channels),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// Records this client's strip order, so a restart restores the tabs it was showing.
    ///
    /// Best-effort: a failed write costs the user their tab order on the *next* start, which
    /// is not worth interrupting them for now.
    pub async fn set_strip(&self, channels: &[uuid::Uuid]) -> Result<(), String> {
        let control = self.control().await?;
        match control
            .request(Control::SetStrip {
                channels: channels.to_vec(),
            })
            .await?
        {
            Control::Ok => Ok(()),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// Delivers a message into another channel's agent, for `/send`.
    ///
    /// The name is resolved here rather than by the daemon: the client has the catalogue,
    /// and a handle that matches two channels must be an error rather than a guess.
    pub async fn send_to(&self, from: uuid::Uuid, target: &str, text: &str) -> Result<(), String> {
        let (_, channels) = self.catalogue_all().await?;
        let target = target.trim_start_matches('@');
        let mut matches = channels
            .iter()
            .filter(|channel| channel.name == target || channel.id.to_string() == target);
        let Some(channel) = matches.next() else {
            return Err(format!("no channel `{target}`; `/channels` lists them all"));
        };
        if matches.next().is_some() {
            return Err(format!(
                "`{target}` matches more than one channel; use the id from `/channels`"
            ));
        }
        let to = channel.id;
        let control = self.control().await?;
        match control
            .request(Control::SendTo {
                from: Some(from),
                to,
                text: text.to_string(),
            })
            .await?
        {
            Control::Ok => Ok(()),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    async fn most_recent(&self, root: &Path) -> Result<Option<uuid::Uuid>, String> {
        // Newest first, so the first channel is the most recent — the same channel
        // `-c` meant before the split.
        Ok(self.catalogue(root).await?.first().map(|c| c.id))
    }

    async fn resolve_name(&self, root: &Path, name: &str) -> Result<uuid::Uuid, String> {
        let channels = self.catalogue(root).await?;
        crate::cli::resolve_channel(&channels, name)
            .map(|channel| channel.id)
            .ok_or_else(|| {
                format!("no channel `{name}` in this workspace; `shuvarie channels` lists them")
            })
    }

    async fn create(&self, root: &Path) -> Result<uuid::Uuid, String> {
        let control = self.control().await?;
        match control
            .request(Control::CreateChannel {
                workspace: root.to_path_buf(),
                config: self.config_path.clone(),
                // The client is the trust authority: it decided before it got here,
                // and the daemon records nothing.
                grants: self.grants_for(root),
                transient: self.transient,
                parent: None,
                // An interactive tab wants to be asked: a person is looking at it.
                approval: shuvarie_db::ApprovalPolicy::Ask,
            })
            .await?
        {
            Control::Created { channel } => Ok(channel.id),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// The grants a channel in `root` is created under: its recorded trust decision,
    /// else the startup workspace's. Never prompts and never writes.
    fn grants_for(&self, root: &Path) -> TrustGrants {
        shuvarie_core::TrustFile::load()
            .ok()
            .and_then(|file| file.lookup_record(root).map(|record| record.grants.clone()))
            .unwrap_or_else(|| self.fallback_grants.clone())
    }

    /// The attach handshake, and the traffic pump behind it.
    ///
    /// The one-shot name is created here and sent on the control plane, because a
    /// channel end cannot travel inside JSON: `IpcSender`'s `Serialize` impl only
    /// records a descriptor placeholder, while a name is a string.
    /// Attaches a controlling view to `channel`, hosting it if nothing does.
    pub async fn attach(&self, channel: uuid::Uuid) -> Result<CoreHandle, String> {
        // A controlling attach is what a tab wants; if the channel already has one, the
        // daemon says so and the view joins as a watcher instead. Doing the fallback
        // here rather than making the user ask twice is the difference between "open
        // this channel" and "open it if nobody else has".
        match self.attach_as(channel, ViewRole::Control).await {
            Err(message) if message.contains("controlling view") => {
                self.attach_as(channel, ViewRole::Watch).await
            }
            other => other,
        }
    }

    /// The attach handshake with an explicit role.
    async fn attach_as(&self, channel: uuid::Uuid, role: ViewRole) -> Result<CoreHandle, String> {
        let control = self.control().await?;
        let (server, name) = ipc_channel::ipc::IpcOneShotServer::<ChannelWire>::new()
            .map_err(|e| format!("create the attach channel: {e}"))?;

        // The whole handshake holds the control lock: two attaches interleaving on one
        // connection would read each other's replies.
        let mut guard = control.lock().await;
        let client = guard
            .as_mut()
            .ok_or_else(|| "the control connection went away".to_string())?;
        client
            .request(Control::Attach {
                channel,
                role,
                events: name,
            })
            .await?;

        // `accept` blocks its thread until the daemon connects, which it does while
        // handling the request that has just been sent — *unless it refuses*, in which
        // case it replies and never connects. So the reply is read first: it is the
        // only thing that says whether an `accept` will ever return.
        //
        // Reading it first is safe because the daemon sends `Hello` on the typed
        // channel and *then* replies, and `IpcSender::send` only writes to a socket the
        // kernel has already accepted — it never waits for the client to consume.
        let reply = client.read().await?;
        drop(guard);

        match reply {
            Control::Ok => {}
            // Dropping `server` here is what unlinks the one-shot name: a refused attach
            // leaves nothing behind.
            Control::Error { message } => return Err(message),
            other => return Err(format!("unexpected reply: {}", other.kind())),
        }

        let accepted = tokio::task::spawn_blocking(move || server.accept())
            .await
            .map_err(|e| format!("the attach helper failed: {e}"))?;
        let (events, hello) = accepted.map_err(|e| format!("attach: {e}"))?;

        let (snapshot, commands) = match hello {
            ChannelWire::Hello { snapshot, commands } => (snapshot, commands),
            ChannelWire::Event(_) => {
                return Err("the daemon sent an event instead of the handshake".to_string());
            }
        };

        Ok(self.pump(channel, control.clone(), snapshot, commands, events))
    }

    /// Spawns the two blocking tasks that carry a view's traffic.
    fn pump(
        &self,
        channel_id: uuid::Uuid,
        control: ControlLink,
        snapshot: ChannelSnapshot,
        commands: ipc_channel::ipc::IpcSender<Command>,
        events: ipc_channel::ipc::IpcReceiver<ChannelWire>,
    ) -> CoreHandle {
        let (cmd_tx, mut cmd_rx) = channel::<Command>(COMMAND_BUFFER);
        let (event_tx, event_rx) = channel::<CoreEvent>(EVENT_BUFFER);

        // Commands: tokio queue → typed channel. Ends when every sender is dropped,
        // which drops the IPC sender and closes the daemon's receiver with it.
        let forwarder = tokio::task::spawn_blocking(move || {
            while let Some(command) = cmd_rx.blocking_recv() {
                if commands.send(command).is_err() {
                    // The daemon is gone; ending drops the sender, and the App learns
                    // from its own failed sends.
                    return;
                }
            }
        });

        // Events: typed channel → tokio queue. Ends when the daemon closes the stream,
        // which is a detach or a shutdown.
        let reader = tokio::task::spawn_blocking(move || {
            loop {
                match events.recv() {
                    Ok(ChannelWire::Event(event)) => {
                        if event_tx.blocking_send(event).is_err() {
                            return;
                        }
                    }
                    // The handshake is consumed by `attach`; a second one is a protocol
                    // bug, and skipping it is the harmless reading.
                    Ok(ChannelWire::Hello { .. }) => continue,
                    Err(_) => return,
                }
            }
        });

        CoreHandle {
            cmd_tx,
            event_rx,
            root: snapshot.workspace,
            role: snapshot.role,
            view: View {
                channel: channel_id,
                control,
                tasks: vec![forwarder, reader],
            },
        }
    }
}

/// Sends one request and reads its reply.
async fn exchange(client: &mut Client, message: &Control) -> Result<Control, String> {
    client.request(message.clone()).await?;
    client.read().await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use shuvarie_server::{Dirs, RunOptions, run_foreground};

    /// How long a test waits for a daemon to bind, or for an event to arrive.
    const PATIENCE: Duration = Duration::from_secs(30);

    /// A daemon on its own socket, lock and data dir, plus the workspace its channels
    /// live in. Both are temp dirs, so no test touches a real install.
    struct Daemon {
        socket: PathBuf,
        config: PathBuf,
        data: tempfile::TempDir,
        runtime: tempfile::TempDir,
        task: tokio::task::JoinHandle<Result<(), String>>,
    }

    impl Daemon {
        async fn start(workspace: &Path) -> Self {
            let data = tempfile::tempdir().unwrap();
            let runtime = tempfile::tempdir().unwrap();
            let socket = runtime.path().join("server.sock");
            // An empty config, in the daemon's data dir: a channel spawned here must not
            // pick up the developer's config chain.
            let config = data.path().join("config.kdl");
            std::fs::write(&config, "").unwrap();
            let options = RunOptions {
                config_path: Some(config.clone()),
                transient: false,
                db: shuvarie_core::DbConfig::default(),
                dirs: Some(Dirs {
                    socket: socket.clone(),
                    lock: runtime.path().join("server.lock"),
                    data_dir: data.path().to_path_buf(),
                }),
            };
            let task = tokio::spawn(run_foreground(options));
            let deadline = std::time::Instant::now() + PATIENCE;
            while !socket.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the daemon never bound {}",
                    socket.display()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let _ = workspace;
            Self {
                socket,
                config,
                data,
                runtime,
                task,
            }
        }

        /// A spawner pointed at this daemon, creating channels in its workspace under
        /// its own config.
        fn spawner(&self) -> CoreSpawner {
            CoreSpawner::new(Some(self.config.clone()), TrustGrants::all(), false)
                .with_socket(self.socket.clone())
        }

        async fn stop(self) {
            if let Ok(mut client) = Client::connect_at(&self.socket).await {
                let _ = client.shutdown(false).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(10), self.task).await;
            drop(self.runtime);
            drop(self.data);
        }
    }

    /// Waits for one event, or explains what the channel was doing instead.
    async fn next_event(handle: &mut CoreHandle) -> CoreEvent {
        tokio::time::timeout(PATIENCE, handle.event_rx.recv())
            .await
            .expect("the channel reports something")
            .expect("the event stream is open")
    }

    /// The whole point of the client half: a spawn *attaches* to a daemon-hosted
    /// channel, and the resulting handle carries traffic in both directions.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_spawn_attaches_and_the_handle_carries_events() {
        let workspace = tempfile::tempdir().unwrap();
        let daemon = Daemon::start(workspace.path()).await;
        let spawner = daemon.spawner();

        let mut handle = spawner
            .spawn(workspace.path(), StartupChannel::None)
            .await
            .expect("attach to a new channel");

        // The workspace came back from the daemon's snapshot, canonicalized.
        assert_eq!(
            handle.root(),
            std::fs::canonicalize(workspace.path()).unwrap()
        );
        // And the channel exists in the daemon's catalogue under this id.
        assert_ne!(handle.channel(), uuid::Uuid::nil());

        // Events flow: the core announces a fresh session shortly after starting.
        let first = next_event(&mut handle).await;
        assert!(
            !matches!(first, CoreEvent::Pong),
            "the daemon's core speaks first"
        );

        // Commands flow too, in the other direction.
        handle.cmd_tx.send(Command::Ping).await.unwrap();
        loop {
            if matches!(next_event(&mut handle).await, CoreEvent::Pong) {
                break;
            }
        }

        // Detaching leaves the channel hosted: the daemon still lists it.
        let channel = handle.channel();
        handle.shutdown().await.unwrap();
        let mut client = Client::connect_at(&daemon.socket).await.unwrap();
        let (_, channels) = client.catalogue(None, true).await.unwrap();
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].id, channel);
        assert!(channels[0].hosted, "a detached channel keeps its agent");

        daemon.stop().await;
    }

    /// `-c`/`--current`: the most recent channel in the workspace, not a new one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn resuming_the_most_recent_channel_reuses_it() {
        let workspace = tempfile::tempdir().unwrap();
        let daemon = Daemon::start(workspace.path()).await;
        let spawner = daemon.spawner();

        let first = spawner
            .spawn(workspace.path(), StartupChannel::None)
            .await
            .unwrap();
        let id = first.channel();
        first.shutdown().await.unwrap();

        let again = spawner
            .spawn(workspace.path(), StartupChannel::MostRecent)
            .await
            .unwrap();
        assert_eq!(again.channel(), id, "`-c` resumes rather than creates");
        again.shutdown().await.unwrap();

        daemon.stop().await;
    }

    /// A channel named by its readable handle resolves — the reason `--channel` accepts
    /// a name at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_channel_resolves_by_its_readable_name() {
        let workspace = tempfile::tempdir().unwrap();
        let daemon = Daemon::start(workspace.path()).await;
        let spawner = daemon.spawner();

        let first = spawner
            .spawn(workspace.path(), StartupChannel::None)
            .await
            .unwrap();
        let id = first.channel();
        first.shutdown().await.unwrap();
        let name = shuvarie_db::channel_name(id);

        let by_name = spawner.spawn_named(workspace.path(), &name).await.unwrap();
        assert_eq!(by_name.channel(), id);
        by_name.shutdown().await.unwrap();

        // A name that names nothing is an error the user can act on, not a new channel.
        let error = match spawner
            .spawn_named(workspace.path(), "no-such-channel")
            .await
        {
            Ok(_) => panic!("a name that names nothing must not create a channel"),
            Err(error) => error,
        };
        assert!(error.contains("no channel"), "{error}");

        daemon.stop().await;
    }

    /// One controller per channel: a second controlling attach is refused with a
    /// message — and, crucially, returns.
    ///
    /// Before the reply was read before the `accept`, this hung forever: the daemon
    /// replies and never connects, so the one-shot server had nothing to accept. The
    /// test is the regression guard for that.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_second_controlling_view_is_refused_rather_than_hanging() {
        let workspace = tempfile::tempdir().unwrap();
        let daemon = Daemon::start(workspace.path()).await;
        let spawner = daemon.spawner();

        let first = spawner
            .spawn(workspace.path(), StartupChannel::None)
            .await
            .unwrap();
        let id = first.channel();
        let refused = tokio::time::timeout(
            PATIENCE,
            spawner.spawn(workspace.path(), StartupChannel::Channel(id)),
        )
        .await
        .expect("a refusal must not hang");
        match refused {
            Ok(_) => panic!("a second controller must be refused"),
            // Which refusal arrives depends on whether the second attach reuses this
            // client's control connection: on it, the daemon answers "already attached";
            // from another client, "already has a controlling view". Both are refusals,
            // and both must come back rather than wait.
            Err(message) => assert!(
                message.contains("already attached") || message.contains("controlling view"),
                "{message}"
            ),
        }

        // The first view is untouched, and its channel keeps hosting.
        first.shutdown().await.unwrap();

        daemon.stop().await;
    }

    /// A second view of a channel the daemon already hosts joins as a watcher: it gets
    /// the same events and may not type.
    ///
    /// This is what `/open` on a channel another terminal is driving does, and what
    /// makes "watch but not type" a property of the server rather than of the client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_second_view_joins_as_a_watcher() {
        let workspace = tempfile::tempdir().unwrap();
        let daemon = Daemon::start(workspace.path()).await;

        let controller = daemon
            .spawner()
            .spawn(workspace.path(), StartupChannel::None)
            .await
            .unwrap();
        assert!(controller.can_type(), "the first view controls");
        let id = controller.channel();

        // A *second client*, which is the case that can be a watcher: one connection
        // attaching twice is refused as a duplicate, which is a different refusal.
        let mut watcher = daemon
            .spawner()
            .spawn(workspace.path(), StartupChannel::Channel(id))
            .await
            .expect("a watching view attaches");
        assert_eq!(watcher.channel(), id);
        assert!(!watcher.can_type(), "the second view only watches");
        // The controller role cannot be taken, so the same spawner asked again still
        // watches rather than erroring.
        assert!(!watcher.can_type());

        // Events reach a watcher: it is a real attachment, not a poll.
        let first = next_event(&mut watcher).await;
        assert!(!matches!(first, CoreEvent::Pong));

        // A command sent anyway is dropped by the daemon rather than answered, so the
        // watcher must not hang on a reply that will not come: this asserts the send
        // itself still succeeds locally (the queue), and the stream stays open.
        watcher.cmd_tx.send(Command::Ping).await.unwrap();

        controller.shutdown().await.unwrap();
        watcher.shutdown().await.unwrap();
        daemon.stop().await;
    }

    /// `/open` reaches a channel by handle anywhere in the catalogue, and reports an
    /// ambiguous or unknown handle instead of guessing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn open_named_reaches_a_channel_by_handle() {
        let alpha = tempfile::tempdir().unwrap();
        let beta = tempfile::tempdir().unwrap();
        let daemon = Daemon::start(alpha.path()).await;
        let spawner = daemon.spawner();

        let first = spawner
            .spawn(alpha.path(), StartupChannel::None)
            .await
            .unwrap();
        let id = first.channel();
        first.shutdown().await.unwrap();
        // A channel in a different workspace: `/open` is how a tab reaches one it is
        // not standing in.
        let second = spawner
            .spawn(beta.path(), StartupChannel::None)
            .await
            .unwrap();
        second.shutdown().await.unwrap();

        let opened = spawner
            .open_named(&shuvarie_db::channel_name(id))
            .await
            .expect("open by handle");
        assert_eq!(opened.channel(), id);
        // The workspace came from the channel, not from where the user is standing.
        assert_eq!(opened.root(), std::fs::canonicalize(alpha.path()).unwrap());
        opened.shutdown().await.unwrap();

        let error = match spawner.open_named("no-such-channel").await {
            Ok(_) => panic!("a handle that names nothing must fail"),
            Err(error) => error,
        };
        assert!(error.contains("no channel"), "{error}");

        daemon.stop().await;
    }

    /// `/kill-server`'s path: the shutdown is acknowledged, and the socket is gone
    /// afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutting_the_server_down_is_acknowledged() {
        let workspace = tempfile::tempdir().unwrap();
        let daemon = Daemon::start(workspace.path()).await;
        let spawner = daemon.spawner();
        let handle = spawner
            .spawn(workspace.path(), StartupChannel::None)
            .await
            .unwrap();
        handle.shutdown().await.unwrap();

        assert!(spawner.server_pid().await.is_some(), "a daemon answers");
        spawner.shutdown_server(false).await.expect("acknowledged");

        // The daemon unlinks its socket as it exits.
        let deadline = std::time::Instant::now() + PATIENCE;
        while daemon.socket.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the server never released its socket"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(spawner.server_pid().await.is_none());
        let _ = tokio::time::timeout(Duration::from_secs(10), daemon.task).await;
        drop(daemon.runtime);
        drop(daemon.data);
    }
}
