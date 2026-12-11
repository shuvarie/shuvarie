//! Starting, stopping and inspecting the daemon.
//!
//! The lifecycle is built around one rule: **the lock file is the authority, not the
//! socket file.** A socket left by a `SIGKILL`ed daemon refuses connections exactly
//! like a socket whose daemon is still binding, so the socket alone cannot say which
//! happened. [`ServerLock`] can, because the kernel drops an advisory lock when the
//! process dies.
//!
//! ```text
//! connect succeeds                    → attach
//! connect refused, lock held          → starting or wedged: retry
//! connect refused, lock free          → crashed daemon: unlink the socket, spawn
//! ```
//!
//! Nothing here detaches a process: `shuvarie server start` spawns
//! `shuvarie server run --foreground` detached and waits for the socket, which keeps
//! this module a plain serve loop that a test can call directly.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use shuvarie_config::DbConfig;
use shuvarie_db::Store;
use shuvarie_ipc::{Acquired, Control, LockInfo, PROTOCOL_MAX, ServerInfo, ServerLock};
use tokio::sync::broadcast;

use crate::catalogue::Catalogue;
use crate::connection::{self, Ctx};
use crate::registry::{HostSpawner, Registry};

/// How often the quiescence sweep runs.
const QUIESCE_TICK: Duration = Duration::from_secs(30);

/// What `server status` reports, whether or not a server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    /// A daemon answered on the control plane.
    pub running: bool,
    /// Its `status` reply, when it answered.
    pub info: Option<ServerInfo>,
    /// Who holds the lock, when nobody answered. A `pid` here with `running == false`
    /// is a daemon that is starting, or one that is wedged and needs `--force`.
    pub holder: Option<LockInfo>,
    pub socket: PathBuf,
    pub lock: PathBuf,
}

impl ServerStatus {
    /// A one-line summary for the CLI.
    pub fn summary(&self) -> String {
        match (&self.info, &self.holder) {
            (Some(info), _) => format!(
                "running (pid {}, {} channel(s) hosted, {} view(s) attached, up {})",
                info.pid,
                info.hosted_channels,
                info.attached_views,
                human_uptime(info.uptime_ms)
            ),
            (None, Some(holder)) => format!(
                "starting or wedged (pid {} holds {}, protocol {}); `shuvarie server stop --force` if it does not answer",
                holder.pid,
                self.lock.display(),
                holder.protocol
            ),
            (None, None) => "not running".to_string(),
        }
    }
}

fn human_uptime(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

/// Asks the daemon what it is doing. Never fails because nothing is running: that is
/// a status, not an error.
pub async fn status() -> ServerStatus {
    let socket = shuvarie_ipc::paths::socket_path().unwrap_or_default();
    let lock = shuvarie_ipc::paths::lock_path().unwrap_or_default();

    let mut client = Client::connect().await;
    let info = match client {
        Ok(ref mut client) => client.status().await.ok(),
        Err(_) => None,
    };
    // Only read the lock when nothing answered: a live daemon holding the lock is
    // already described by its own status, and reading it would be a second syscall
    // for the same answer.
    let holder = if info.is_some() {
        None
    } else {
        ServerLock::holder(&lock).ok().flatten()
    };
    ServerStatus {
        running: info.is_some(),
        info,
        holder,
        socket,
        lock,
    }
}

/// Asks the daemon to stop, falling back to a signal when it does not answer.
///
/// `force` interrupts in-flight turns. A turn's committed messages are already
/// persisted per message, so only the tokens in flight are lost — which is why the
/// gentle path asks first.
pub async fn stop(force: bool) -> Result<String, String> {
    let lock = shuvarie_ipc::paths::lock_path().map_err(|e| e.to_string())?;
    if let Ok(mut client) = Client::connect().await {
        client.shutdown(force).await?;
        return Ok("server stopped".to_string());
    }

    // Nothing answered. If the lock is free, there is nothing to stop — and saying so
    // is more useful than an error.
    let Some(holder) = ServerLock::holder(&lock).map_err(|e| e.to_string())? else {
        return Ok("no server was running".to_string());
    };

    // A wedged daemon: the control plane is unresponsive but the process is alive and
    // named in the lock. This is the one place a signal is the right answer.
    signal(holder.pid)?;
    Ok(format!(
        "server (pid {}) did not answer; sent a termination signal",
        holder.pid
    ))
}

#[cfg(unix)]
fn signal(pid: u32) -> Result<(), String> {
    // SAFETY: `kill` takes a pid and a signal number; a `pid` read from the lock file
    // is validated against 0 first, and the call cannot violate memory safety.
    let rc = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("signal {pid}: {}", std::io::Error::last_os_error()))
    }
}

#[cfg(not(unix))]
fn signal(_pid: u32) -> Result<(), String> {
    Err("stopping an unresponsive server is only implemented on Unix".to_string())
}

/// Where a daemon keeps its files. Tests and embedded callers pass their own; the
/// CLI leaves it `None` and gets the platform directories.
#[derive(Debug, Clone)]
pub struct Dirs {
    pub socket: PathBuf,
    pub lock: PathBuf,
    pub data_dir: PathBuf,
}

/// What a foreground serve needs.
#[derive(Default)]
pub struct RunOptions {
    /// The `--config` file, if the daemon was started with one.
    pub config_path: Option<PathBuf>,
    /// `--transient`: channels run on in-memory stores.
    pub transient: bool,
    /// The store file override (`db { path }`), or the default.
    pub db: DbConfig,
    /// Where to put the socket, lock and store. `None` = the platform directories,
    /// which is what the CLI wants and what a test must not use.
    pub dirs: Option<Dirs>,
}

/// Runs the daemon in the foreground until it is asked to stop.
///
/// Returns once the socket is unlinked and the lock released, so "the daemon is gone"
/// and "this function returned" mean the same thing.
pub async fn run_foreground(options: RunOptions) -> Result<(), String> {
    let dirs = match options.dirs.clone() {
        Some(dirs) => dirs,
        None => Dirs {
            socket: shuvarie_ipc::paths::socket_path().map_err(|e| e.to_string())?,
            lock: shuvarie_ipc::paths::lock_path().map_err(|e| e.to_string())?,
            data_dir: shuvarie_config::data_dir().map_err(|e| e.to_string())?,
        },
    };
    // Private, not merely created: this directory holds `data.db` — every transcript, every
    // prompt, every tool output — and the daemon's log. The runtime dir's `0700` protects the
    // socket; this one protects the conversations, and it is the more valuable of the two.
    // `create_dir_all` alone would honour the process umask and land on `0755`.
    shuvarie_config::ensure_private_dir(&dirs.data_dir).map_err(|e| format!("data dir: {e}"))?;
    if let Some(parent) = dirs.socket.parent() {
        // `Dirs` is supplied by tests and embedded callers, so the directory the socket is
        // bound into is not necessarily the one `paths::socket_path` already made private.
        shuvarie_config::ensure_private_dir(parent).map_err(|e| format!("runtime dir: {e}"))?;
    }
    let lock_path = dirs.lock.clone();
    let socket = dirs.socket.clone();
    let data_dir = dirs.data_dir.clone();

    let info = LockInfo {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        protocol: PROTOCOL_MAX,
        started_at_ms: epoch_ms(),
    };
    let lock = match ServerLock::acquire(&lock_path, info).map_err(|e| e.to_string())? {
        Acquired::Lock(lock) => lock,
        Acquired::Busy(holder) => {
            return Err(match holder {
                Some(holder) => format!(
                    "a server is already running (pid {}, protocol {})",
                    holder.pid, holder.protocol
                ),
                None => "a server is already running".to_string(),
            });
        }
    };

    // The lock is ours: nobody else can be mid-bind, so a socket file here is a
    // crashed daemon's and is safe to remove.
    shuvarie_ipc::front_door::remove_stale(&socket).map_err(|e| e.to_string())?;
    let listener = shuvarie_ipc::front_door::bind(&socket)
        .await
        .map_err(|e| format!("bind {}: {e}", socket.display()))?;

    let store = Store::open_catalogue_in(&data_dir, &options.db)
        .await
        .map_err(|e| format!("store: {e}"))?;
    // A crash between deleting attachment rows and reclaiming their blobs leaves the
    // bytes behind with nothing that would ever revisit them; start-up is the one point
    // where the whole table can be checked cheaply.
    if let Err(e) = {
        let mut store = store.clone();
        store.gc_blobs().await
    } {
        eprintln!("server: attachment blob sweep failed: {e}");
    }
    let registry = Registry::new();
    let ctx = Arc::new(Ctx {
        catalogue: Catalogue::new(store, registry.clone()),
        registry: registry.clone(),
        spawner: HostSpawner::new(
            options.config_path,
            options.transient,
            Some(data_dir.clone()),
        )
        .with_registry(registry.clone()),
        started: Instant::now(),
        data_dir: data_dir.clone(),
        socket: socket.clone(),
        // Sampled here, at startup, from the environment this process inherited: that is
        // exactly what a later client will compare its own environment against.
        env_fingerprint: shuvarie_ipc::env_fingerprint(),
        shutdown: broadcast::channel(1).0,
    });
    let mut shutdown = ctx.shutdown.subscribe();
    eprintln!("shuvarie server: listening on {}", socket.display());

    // `channels { idle-minutes }`: drop an unattended, idle channel's agent. The tick
    // is shorter than any sane idle window, so the knob is honoured within a tick.
    let idle = shuvarie_core::Config::load()
        .ok()
        .and_then(|config| config.channels.idle());
    let mut quiesce_tick = tokio::time::interval(QUIESCE_TICK);
    quiesce_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    quiesce_tick.reset();

    loop {
        tokio::select! {
            // `accept` is the only thing that ever blocks here; every client gets its
            // own task, and the socket file is never touched again.
            accepted = accept(&listener) => {
                match accepted {
                    Ok(Some(stream)) => {
                        // Another user on the same machine is refused before a frame is
                        // read: the 0700 runtime dir is the real boundary, and this is
                        // what makes a misconfigured one fail loudly.
                        match shuvarie_ipc::front_door::peer_is_self(&stream) {
                            Ok(true) => {
                                let ctx = ctx.clone();
                                tokio::spawn(async move {
                                    connection::serve(stream, connection::Connection::new(), ctx)
                                        .await;
                                });
                            }
                            Ok(false) => {
                                eprintln!("server: refused a connection from another user");
                            }
                            Err(e) => eprintln!("server: peer check failed: {e}"),
                        }
                    }
                    // A failed accept is a transient condition (a client that vanished
                    // mid-handshake); the listener is still good.
                    Ok(None) => {}
                    Err(e) => eprintln!("server: accept: {e}"),
                }
            }
            _ = shutdown.recv() => {
                eprintln!("shuvarie server: shutting down");
                break;
            }
            _ = quiesce_tick.tick(), if idle.is_some() => {
                let Some(window) = idle else { continue };
                let quiesced = registry.quiesce(window).await;
                if quiesced > 0 {
                    eprintln!("shuvarie server: quiesced {quiesced} idle channel(s)");
                }
            }
        }
    }

    // Stop every host, then put the disk back the way it was.
    for host in registry.drain().await {
        host.shutdown().await;
    }
    let _ = std::fs::remove_file(&socket);
    drop(lock);
    Ok(())
}

/// Accepts one connection, mapping a torn or aborted handshake to `Ok(None)`.
async fn accept(
    listener: &interprocess::local_socket::tokio::Listener,
) -> Result<Option<interprocess::local_socket::tokio::Stream>, std::io::Error> {
    use interprocess::local_socket::traits::tokio::Listener as _;
    match listener.accept().await {
        Ok(stream) => Ok(Some(stream)),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(None),
        // A client that connects and immediately closes can surface as
        // `ConnectionAborted` on some platforms; it is not a listener failure.
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => Ok(None),
        Err(e) => Err(e),
    }
}

/// A blocking-free control-plane client, for the CLI's `status` and `stop`.
pub struct Client {
    stream: interprocess::local_socket::tokio::Stream,
    /// What the daemon said about itself at `Hello`.
    ///
    /// Kept rather than discarded because the version and environment it reports are the
    /// only way a client can tell whether the daemon is the one its own binary expects.
    info: shuvarie_ipc::ServerInfo,
}

impl Client {
    /// Connects to a running daemon, or reports that there is none.
    pub async fn connect() -> Result<Self, String> {
        let socket = shuvarie_ipc::paths::socket_path().map_err(|e| e.to_string())?;
        Self::connect_at(&socket).await
    }

    /// [`connect`](Self::connect) against a specific socket, for a test or an embedded
    /// daemon that is not in the platform runtime dir.
    pub async fn connect_at(socket: &Path) -> Result<Self, String> {
        let stream = shuvarie_ipc::front_door::connect_to(socket)
            .await
            .map_err(|e| e.to_string())?;
        let mut client = Self {
            stream,
            info: shuvarie_ipc::ServerInfo::default(),
        };
        client.hello().await?;
        Ok(client)
    }

    /// What the daemon reported at `Hello`: pid, version, protocol, environment fingerprint.
    pub fn server_info(&self) -> &shuvarie_ipc::ServerInfo {
        &self.info
    }

    /// How this client differs from the daemon it is talking to, in either direction.
    ///
    /// `Ok(Skew)` is normal and usually empty; a mismatch is a warning, not a failure, because
    /// a client one build behind a running daemon works fine.
    pub fn skew(&self) -> shuvarie_ipc::Skew {
        shuvarie_ipc::Skew::of(&self.info, &shuvarie_ipc::env_fingerprint())
    }

    async fn hello(&mut self) -> Result<(), String> {
        let hello = shuvarie_ipc::ClientHello {
            protocol_min: shuvarie_ipc::PROTOCOL_MIN,
            protocol_max: PROTOCOL_MAX,
            client: format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
            pid: std::process::id(),
        };
        self.request(Control::Hello { hello }).await?;
        match self.read().await? {
            Control::Welcome { info, .. } => {
                self.info = info;
                Ok(())
            }
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply to hello: {}", other.kind())),
        }
    }

    /// Sends a request and reads the next reply.
    pub async fn request(&mut self, control: Control) -> Result<(), String> {
        shuvarie_ipc::front_door::write_control(&mut self.stream, &control)
            .await
            .map_err(|e| e.to_string())
    }

    /// Reads one reply.
    pub async fn read(&mut self) -> Result<Control, String> {
        match shuvarie_ipc::front_door::read_control(&mut self.stream)
            .await
            .map_err(|e| e.to_string())?
        {
            Some(control) => Ok(control),
            None => Err("the server closed the connection".to_string()),
        }
    }

    /// `Status` → `ServerInfo`.
    pub async fn status(&mut self) -> Result<ServerInfo, String> {
        self.request(Control::Status).await?;
        match self.read().await? {
            Control::StatusReply { info } => Ok(info),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// `Shutdown` → acknowledged. The acknowledgment is what makes this reliable: the
    /// command does not return until the daemon has said it heard.
    pub async fn shutdown(&mut self, force: bool) -> Result<(), String> {
        self.request(Control::Shutdown { force }).await?;
        match self.read().await? {
            Control::Ok => Ok(()),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// `Vacuum` → how many channels were (or would be) removed.
    pub async fn vacuum(&mut self, dry_run: bool) -> Result<usize, String> {
        self.request(Control::Vacuum { dry_run }).await?;
        match self.read().await? {
            Control::Vacuumed { channels } => Ok(channels),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }

    /// `Catalogue` → the channels this workspace has.
    pub async fn catalogue(
        &mut self,
        workspace: Option<&Path>,
        all: bool,
    ) -> Result<
        (
            Vec<shuvarie_ipc::WorkspaceEntry>,
            Vec<shuvarie_ipc::ChannelEntry>,
        ),
        String,
    > {
        self.request(Control::Catalogue {
            workspace: workspace.map(Path::to_path_buf),
            all,
        })
        .await?;
        match self.read().await? {
            Control::CatalogueReply {
                workspaces,
                channels,
            } => Ok((workspaces, channels)),
            Control::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {}", other.kind())),
        }
    }
}

fn epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}
