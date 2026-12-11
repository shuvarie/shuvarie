//! One client connection: the control plane's request/response loop.
//!
//! A connection is a control stream to the front door, and it may hold attachments to
//! several channels at once. The stream itself is cold — the hot traffic is on the
//! per-attachment typed channels — so everything here is bookkeeping: who is attached
//! to what, and cleaning up when the client stops answering.
//!
//! The one handshake worth reading twice is `Attach`. The client creates an
//! `IpcOneShotServer`, sends its name, and this side connects and sends
//! [`ChannelWire::Hello`] carrying the sender the client will use for commands. That
//! indirection is forced: `IpcSender` serializes as a descriptor placeholder, so a
//! channel end cannot travel inside the control plane's JSON, while a one-shot *name*
//! is just a string.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use shuvarie_config::TrustGrants;
use shuvarie_core::StartupChannel;
use shuvarie_ipc::{
    ChannelSnapshot, ChannelWire, ClientHello, Control, PROTOCOL_MAX, PROTOCOL_MIN, ServerInfo,
    ViewRole,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::broadcast;

use crate::catalogue::{Catalogue, Scope};
use crate::registry::{HostSpawner, Registry, Sink};

/// What a connection knows after `Hello`.
#[derive(Debug, Default)]
pub struct Connection {
    protocol: u32,
    client: Option<ClientHello>,
    /// Attached channels, with the view id the host handed back and the granted role.
    views: std::collections::HashMap<uuid::Uuid, (u64, ViewRole)>,
}

impl Connection {
    pub fn new() -> Self {
        Self::default()
    }

    /// The protocol this connection settled on; `0` before `Hello`.
    pub fn protocol(&self) -> u32 {
        self.protocol
    }

    /// The channels this connection is attached to.
    pub fn attached(&self) -> Vec<uuid::Uuid> {
        self.views.keys().copied().collect()
    }
}

/// Everything a connection needs to serve requests.
pub struct Ctx {
    pub catalogue: Catalogue,
    pub registry: Registry,
    pub spawner: HostSpawner,
    pub started: Instant,
    pub data_dir: PathBuf,
    pub socket: PathBuf,
    /// The provider-relevant environment this daemon was started with, hashed once.
    ///
    /// Computed at startup and kept: the point of the fingerprint is the environment the
    /// daemon *inherited*, so re-reading `std::env` on every `status` would describe
    /// nothing new and could only ever differ if the process mutated its own environment.
    pub env_fingerprint: String,
    /// Fires when the daemon is shutting down.
    pub shutdown: broadcast::Sender<()>,
}

impl Ctx {
    /// The `status` reply.
    pub async fn info(&self) -> ServerInfo {
        ServerInfo {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            protocol: PROTOCOL_MAX,
            started_at_ms: epoch_ms() - self.started.elapsed().as_millis() as i64,
            uptime_ms: self.started.elapsed().as_millis() as i64,
            hosted_channels: self.registry.len().await,
            attached_views: self.registry.view_count().await,
            open_fds: open_fd_count(),
            env_fingerprint: self.env_fingerprint.clone(),
            data_dir: self.data_dir.clone(),
            socket: self.socket.clone(),
        }
    }
}

/// Serves one connection until the client goes away.
///
/// Every `Detach` and every dropped connection releases this side's view ids, so a
/// client that dies without a word does not leave a channel believing it is watched.
pub async fn serve<S>(mut stream: S, mut connection: Connection, ctx: Arc<Ctx>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let control = match shuvarie_ipc::front_door::read_control(&mut stream).await {
            Ok(Some(control)) => control,
            // A clean disconnect, or a frame that could not be decoded. Either way the
            // client is not going to be talked to again.
            Ok(None) | Err(_) => break,
        };
        if !control.is_request() {
            let _ = reply(
                &mut stream,
                Control::Error {
                    message: format!("`{}` is a server reply, not a request", control.kind()),
                },
            )
            .await;
            continue;
        }

        if handle(&mut stream, &mut connection, &ctx, control).await {
            break;
        }
    }

    // Release this connection's views. The channels keep hosting: a client leaving is
    // not a channel ending, which is the whole point of `/detach`.
    for (channel, (view, _role)) in std::mem::take(&mut connection.views) {
        ctx.registry.detach(channel, view).await;
    }
}

/// Handles one request. `true` means the connection should close.
async fn handle<S>(
    stream: &mut S,
    connection: &mut Connection,
    ctx: &Arc<Ctx>,
    control: Control,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match control {
        Control::Hello { hello } => match hello.negotiate(PROTOCOL_MIN, PROTOCOL_MAX) {
            Ok(protocol) => {
                connection.protocol = protocol;
                connection.client = Some(hello);
                let info = ctx.info().await;
                let _ = reply(stream, Control::Welcome { protocol, info }).await;
                false
            }
            Err(message) => {
                // No overlap is the one hard refusal: neither side can send the other
                // anything it will understand.
                let _ = reply(stream, Control::Error { message }).await;
                true
            }
        },

        Control::Status => {
            let info = ctx.info().await;
            let _ = reply(stream, Control::StatusReply { info }).await;
            false
        }

        Control::Catalogue { workspace, all } => {
            let scope = match (&workspace, all) {
                (Some(path), false) => Scope::Workspace(path.clone()),
                _ => Scope::All,
            };
            let reply_control = match (
                ctx.catalogue.channels(&scope).await,
                ctx.catalogue.workspaces().await,
            ) {
                (Ok(channels), Ok(workspaces)) => Control::CatalogueReply {
                    workspaces,
                    channels,
                },
                (Err(message), _) | (_, Err(message)) => Control::Error { message },
            };
            let _ = reply(stream, reply_control).await;
            false
        }

        Control::CreateChannel {
            workspace,
            grants,
            config,
            approval,
            parent,
            // Transience is a daemon-wide option (`server --transient`), not a per-request
            // one: a channel cannot be in-memory in a daemon whose store is on disk.
            transient: _,
        } => {
            if connection.protocol == 0 {
                let _ = reply(
                    stream,
                    Control::Error {
                        message: "say Hello before creating a channel".to_string(),
                    },
                )
                .await;
                return false;
            }
            let _ = create(stream, ctx, workspace, grants, config, approval, parent).await;
            false
        }

        Control::SetStrip { channels } => {
            // A strip entry the server has not seen is dropped rather than rejected: the
            // client learned the id from the catalogue a moment ago, so the only way one is
            // missing is a delete in between, and failing the whole order for that would
            // lose the ordering of the rest.
            let known: std::collections::HashSet<_> = ctx
                .catalogue
                .channels(&Scope::All)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|channel| channel.id)
                .collect();
            let channels: Vec<_> = channels
                .into_iter()
                .filter(|channel| known.contains(channel))
                .collect();
            match ctx.catalogue.set_strip(&channels).await {
                Ok(()) => {
                    let _ = reply(stream, Control::Ok).await;
                }
                Err(message) => {
                    let _ = reply(stream, Control::Error { message }).await;
                }
            }
            false
        }

        Control::Strip => {
            match ctx.catalogue.strip().await {
                Ok(channels) => {
                    let _ = reply(stream, Control::StripReply { channels }).await;
                }
                Err(message) => {
                    let _ = reply(stream, Control::Error { message }).await;
                }
            }
            false
        }

        Control::SendTo { from, to, text } => {
            let result = relay(ctx, from, to, text).await;
            match result {
                Ok(()) => {
                    let _ = reply(stream, Control::Ok).await;
                }
                Err(message) => {
                    let _ = reply(stream, Control::Error { message }).await;
                }
            }
            false
        }

        Control::Attach {
            channel,
            role,
            events,
        } => {
            let _ = attach(stream, connection, ctx, channel, role, events).await;
            false
        }

        Control::Detach { channel } => {
            if let Some((view, _role)) = connection.views.remove(&channel) {
                ctx.registry.detach(channel, view).await;
            }
            let _ = reply(stream, Control::Detached { channel }).await;
            false
        }

        Control::PermissionDecide {
            channel,
            ask,
            decision,
        } => {
            // Only a view attached to *this* channel may answer, and only a controlling
            // one: the role is the one granted at attach, not one the client claims now.
            let result = match connection.views.get(&channel).copied() {
                None => Err(format!("this client is not attached to {channel}")),
                Some((_, role)) => decide(ctx, channel, role, ask, decision).await,
            };
            match result {
                Ok(()) => {
                    let _ = reply(stream, Control::Ok).await;
                }
                Err(message) => {
                    let _ = reply(stream, Control::Error { message }).await;
                }
            }
            false
        }

        Control::Shutdown { .. } => {
            // Answer before the loop tears the daemon down, so the client is not left
            // guessing whether the request arrived.
            let _ = reply(stream, Control::Ok).await;
            let _ = ctx.shutdown.send(());
            true
        }

        Control::Vacuum { dry_run } => {
            // Removing a workspace's channels is destructive, so `dry_run` is the mode a
            // cautious user reaches for first: it counts exactly what the real run would
            // delete.
            let channels = if dry_run {
                match ctx.catalogue.vacuum_candidates().await {
                    Ok(count) => count,
                    Err(message) => {
                        let _ = reply(stream, Control::Error { message }).await;
                        return false;
                    }
                }
            } else {
                match ctx.catalogue.vacuum().await {
                    Ok(count) => count,
                    Err(message) => {
                        let _ = reply(stream, Control::Error { message }).await;
                        return false;
                    }
                }
            };
            let _ = reply(stream, Control::Vacuumed { channels }).await;
            false
        }

        Control::ImportSession { path } => {
            // The file is read here, on the daemon, because the daemon is the only
            // process that opens the store. The client names the path; both run on one
            // machine, so the path means the same thing on both sides.
            match import(stream, ctx, &path).await {
                Ok(()) => {}
                Err(message) => {
                    let _ = reply(stream, Control::Error { message }).await;
                }
            }
            false
        }

        Control::ExportChannel { channel, dest } => {
            match ctx.catalogue.export(channel, dest.as_deref()).await {
                Ok((channel, path)) => {
                    let _ = reply(stream, Control::Exported { channel, path }).await;
                }
                Err(message) => {
                    let _ = reply(stream, Control::Error { message }).await;
                }
            }
            false
        }

        // A reply where a request was expected: `is_request` filters these out, so this
        // arm is unreachable, but an enum cannot be matched exhaustively otherwise.
        Control::Welcome { .. }
        | Control::CatalogueReply { .. }
        | Control::Created { .. }
        | Control::Exported { .. }
        | Control::Detached { .. }
        | Control::StripReply { .. }
        | Control::StatusReply { .. }
        | Control::Vacuumed { .. }
        | Control::Ok
        | Control::Error { .. }
        | Control::ChannelGone { .. }
        | Control::Notice { .. } => false,
    }
}

/// Creates a channel and hosts it, then reports it.
async fn create<S>(
    stream: &mut S,
    ctx: &Arc<Ctx>,
    workspace: PathBuf,
    grants: TrustGrants,
    config: Option<PathBuf>,
    approval: shuvarie_db::ApprovalPolicy,
    parent: Option<uuid::Uuid>,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let id = match ctx
        .catalogue
        .create_with(&workspace, "untitled", approval, parent)
        .await
    {
        Ok(created) => created,
        Err(message) => {
            let _ = reply(stream, Control::Error { message }).await;
            return Ok(());
        }
    };
    // A child lands in its parent's project, not the one the client named, so the
    // workspace to spawn against is the one the store reports.
    let workspace = id.workspace;
    let id = id.id;
    // Host it before replying, so the client's immediate attach finds an agent.
    let host = match ctx
        .spawner
        .spawn(
            id,
            &workspace,
            &grants,
            StartupChannel::Channel(id),
            config,
            approval,
        )
        .await
    {
        Ok(host) => host,
        Err(message) => {
            let _ = reply(stream, Control::Error { message }).await;
            return Ok(());
        }
    };
    if let Err(message) = ctx.registry.insert(host).await {
        let _ = reply(stream, Control::Error { message }).await;
        return Ok(());
    }
    match ctx.catalogue.channel(id).await {
        Ok(Some(channel)) => {
            let _ = reply(stream, Control::Created { channel }).await;
        }
        Ok(None) => {
            let _ = reply(
                stream,
                Control::Error {
                    message: format!("channel {id} vanished right after creation"),
                },
            )
            .await;
        }
        Err(message) => {
            let _ = reply(stream, Control::Error { message }).await;
        }
    }
    Ok(())
}

/// Imports a `ChannelFile` from disk and reports the channel it became.
async fn import<S>(stream: &mut S, ctx: &Arc<Ctx>, path: &PathBuf) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let json =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let file = shuvarie_db::ChannelFile::from_json(&json)
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    let id = ctx.catalogue.import(&file).await?;
    match ctx.catalogue.channel(id).await? {
        Some(channel) => {
            let _ = reply(stream, Control::Created { channel }).await;
        }
        // The import succeeded but the channel is not listable (its workspace row is
        // unclaimed); naming it is still better than a bare `Ok`.
        None => {
            let _ = reply(
                stream,
                Control::Notice {
                    message: format!("imported channel {id}"),
                },
            )
            .await;
        }
    }
    Ok(())
}

/// Routes one permission answer into its channel's core.
async fn decide(
    ctx: &Arc<Ctx>,
    channel: uuid::Uuid,
    role: ViewRole,
    ask: u64,
    decision: shuvarie_core::permissions::PermissionAnswer,
) -> Result<(), String> {
    let sender = ctx
        .registry
        .with_host(channel, |host| host.commands.clone())
        .await
        .ok_or_else(|| format!("channel {channel} is not hosted"))?;
    if !role.is_control() {
        return Err("this view is only watching; it cannot answer an ask".to_string());
    }
    sender
        .send(shuvarie_core::Command::PermissionDecide { id: ask, decision })
        .await
        .map_err(|_| "the channel's agent is no longer running".to_string())
}

/// Hosts a channel if nothing is, and hands back its command sender.
///
/// Both `Attach` and `SendTo` need this: `shuvarie send` into a channel nobody is serving
/// must start its agent, exactly as opening it would.
async fn ensure_hosted(ctx: &Arc<Ctx>, channel: uuid::Uuid) -> Result<(), String> {
    if ctx.registry.is_hosted(channel).await {
        return Ok(());
    }
    let Some(entry) = ctx.catalogue.channel(channel).await? else {
        return Err(format!("no channel {channel} exists in the database"));
    };
    let approval = ctx.catalogue.approval_of(channel).await?;
    ctx.spawner
        .spawn(
            channel,
            // The channel names its own project; a channel whose workspace row is gone
            // cannot host, because its tools would have nowhere to resolve.
            &entry.workspace,
            &TrustGrants::all(),
            StartupChannel::Channel(channel),
            None,
            approval,
        )
        .await?;
    Ok(())
}

/// Delivers a message into another channel's agent.
///
/// The text is prefixed with where it came from, because the receiving transcript is a
/// conversation with a model: an instruction with no author reads as user intent, and
/// "another channel asked you to" is materially different. Only a client can send one of
/// these — no agent holds a control connection — so two channels cannot ping-pong
/// unprompted, which is what keeps mention-delivery from being an agent loop.
async fn relay(
    ctx: &Arc<Ctx>,
    from: Option<uuid::Uuid>,
    to: uuid::Uuid,
    text: String,
) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("a message needs something in it".to_string());
    }
    ensure_hosted(ctx, to).await?;
    let prefix = match from {
        Some(from) => format!("@{}\n\n", shuvarie_db::channel_name(from)),
        // No sender named: the message is still not the user's own words in *this*
        // channel's conversation, so it keeps the marker that says so.
        None => "@another channel\n\n".to_string(),
    };
    let sender = ctx
        .registry
        .with_host(to, |host| host.commands.clone())
        .await
        .ok_or_else(|| format!("channel {to} is not hosted"))?;
    sender
        .send(shuvarie_core::Command::SendMessage {
            content: format!("{prefix}{text}"),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .map_err(|_| "the channel's agent is no longer running".to_string())
}

/// The attach handshake: connect to the client's one-shot name, then say `Hello`.
async fn attach<S>(
    stream: &mut S,
    connection: &mut Connection,
    ctx: &Arc<Ctx>,
    channel: uuid::Uuid,
    role: ViewRole,
    events: String,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    macro_rules! refuse {
        ($($arg:tt)*) => {{
            let message = format!($($arg)*);
            let _ = reply(stream, Control::Error { message: message.clone() }).await;
            return Err(message);
        }};
    }

    if connection.protocol == 0 {
        refuse!("say Hello before attaching");
    }
    if connection.views.contains_key(&channel) {
        refuse!("this client is already attached to {channel}");
    }
    let Some(entry) = ctx.catalogue.channel(channel).await? else {
        refuse!("no channel {channel} exists in the database");
    };
    // The attach snapshot carries the client's own scroll position, so the same channel
    // reopens where this client left it.
    let scroll = ctx.catalogue.scroll_of(channel).await.unwrap_or_default();

    // One controller per channel: a second would race the first on permission answers,
    // and the user could not tell which terminal is in charge.
    if role.is_control() && ctx.registry.control_taken(channel).await {
        refuse!("channel {channel} already has a controlling view; attach to watch");
    }

    // Host it if nothing is: `shuvarie open` on a channel nobody is serving must start
    // its agent, not fail.
    if let Err(message) = ensure_hosted(ctx, channel).await {
        refuse!("{message}");
    }

    let sender = match ipc_channel::ipc::IpcSender::<ChannelWire>::connect(events) {
        Ok(sender) => sender,
        Err(e) => refuse!("connect to the client's attach channel: {e}"),
    };

    let hosted = ctx
        .registry
        .with_host(channel, |host| (host.commands.clone(), host.streaming()))
        .await;
    let Some((core_commands, streaming)) = hosted else {
        refuse!("channel {channel} stopped being hosted during the handshake");
    };

    // The client's commands arrive on its own IPC pair and are forwarded into the
    // core's mpsc. The proxy is also the one place a `Watch` view's input is refused:
    // doing it here means a buggy client cannot type by ignoring its snapshot.
    let (commands, inbound) = match ipc_channel::ipc::channel::<shuvarie_core::Command>() {
        Ok(pair) => pair,
        Err(e) => refuse!("create the command channel: {e}"),
    };
    tokio::spawn(forward_commands(inbound, core_commands, role, channel));

    let snapshot = ChannelSnapshot {
        channel,
        name: entry.name,
        title: entry.title,
        workspace: entry.workspace,
        parent: None,
        role,
        scroll,
        streaming,
        message_count: entry.message_count,
        protocol: connection.protocol,
    };
    if let Err(e) = sender.send(ChannelWire::Hello { commands, snapshot }) {
        refuse!("send the attach handshake: {e}");
    }

    let Some(view) = ctx
        .registry
        .attach(
            channel,
            Sink {
                sender,
                role,
                protocol: connection.protocol,
            },
        )
        .await
    else {
        refuse!("channel {channel} stopped being hosted during the handshake");
    };
    connection.views.insert(channel, (view, role));
    let _ = reply(stream, Control::Ok).await;
    Ok(())
}

/// Forwards a client's commands into its channel's core.
///
/// Ends when the client closes the pair — `ChannelClosed` from the OS, not a timeout
/// heuristic — which is how a crashed TUI is noticed without a heartbeat.
///
/// A `Watch` view's commands are dropped rather than forwarded. That cannot normally
/// happen (the client sees its role in the snapshot), and refusing here is what makes
/// "a watcher cannot type" a property of the server rather than of the client.
async fn forward_commands(
    inbound: ipc_channel::ipc::IpcReceiver<shuvarie_core::Command>,
    into: tokio::sync::mpsc::Sender<shuvarie_core::Command>,
    role: ViewRole,
    channel: uuid::Uuid,
) {
    loop {
        match inbound.recv() {
            Ok(command) => {
                if !role.is_control() {
                    eprintln!("server: dropped a command from a watching view of {channel}");
                    continue;
                }
                if into.send(command).await.is_err() {
                    // The core is gone; nothing left to forward to.
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

async fn reply<S>(stream: &mut S, control: Control) -> Result<(), shuvarie_ipc::IpcError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    shuvarie_ipc::front_door::write_control(stream, &control).await
}

/// Milliseconds since the Unix epoch, for the control plane's timestamps.
fn epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// How many file descriptors this process has open, where the platform reports it.
///
/// `status` prints it because a descriptor ceiling is better seen than discovered as
/// `EMFILE`: two pairs per attachment plus the LSP and MCP children is far fewer than
/// 1024, but not obviously so.
fn open_fd_count() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc/self/fd")
            .ok()
            .map(|entries| entries.count())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
