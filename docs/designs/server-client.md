# Server/client architecture and channels

Today one process is everything: the TUI, the agent loop, the tools, the LSP and MCP managers, the
store. `/newtab` buys a second agent by spawning a second core *task* in the same process, and the
store is either the workspace's own `.shuvarie/data.db` or — opt-in through `db { global-store }` —
a shared one in the data dir.

Two things happen here, and they are one change:

1. **A daemon** that owns every agent and the one global database, and a **TUI client** that owns the
   terminal and nothing else.
2. **Sessions and tabs become one concept: the channel**, borrowed from
   [Autolith](https://autolith.rocks) — a *World of Channels* run by a world server that has no
   terminal ([architecture](https://github.com/lambda-symbolics/autolith/blob/master/docs/architecture.org)).
   A channel is a durable, named conversation with its own workspace, its own agent settings, its
   own children, and a live state that outlives every client attached to it.

They are one change because each makes the other honest. A daemon whose clients own the tab is a
daemon serving a fiction: the agent you "closed" has to keep running, and the thing you left has to
still be there tomorrow. A channel that is a database row with no host is equally a fiction: "unread
output" and "a turn I started an hour ago" need something running them.

**This is a record now.** Every phase below has landed; each one keeps its landed notes rather
than being rewritten into a tidy summary, because what a phase found on the way is the part worth
reading twice. The sections before the phases describe the decisions the phases implemented, in the
tense they were written in.

What the work touched, as it stood when the plan was written:

- `src/spawn.rs`, `src/main.rs` — the client side of spawning *(now the IPC client)*
- `src/tui/tabs.rs`, `src/tui.rs` (`Cores`, `:110`) — what became views (`Cores` → `Views`)
- `crates/core/src/core_task.rs` (`run`, `:299`) — the loop that became a channel host
- `crates/core/src/command.rs`, `crates/core/src/event.rs` — the seam the split landed on
- `crates/db/src/store.rs`, `crates/db/src/dir_map.rs` — *(one unscoped store; `dir_map` gone)*
- `crates/db/src/model.rs:196` — `Session`, the row that became `Channel`
- `crates/ipc`, `crates/server` — new: the IPC layer and the channel hosts

## What a channel is

Three things collapse into one:

| Was | Is now |
| --- | --- |
| **Session** — a durable row, a message tree, resumable with `-s`, listed by the picker | the channel's *transcript*: one row plus its messages |
| **Tab** — a process-local agent in a workspace, one session at a time, gone when the TUI exits | the channel's *host*: a core task the server runs, quiesced only when idle |
| **`SessionType::Worker`** — a subagent conversation hanging off a parent | a *child channel*: same model, `parent_id` set |

```rust
pub struct Channel {
    id: uuid::Uuid,              // durable identity; what everything addresses
    name: String,                // readable handle: "brisk-falcon", what @mentions use
    title: String,               // mutable display title (first prompt, /title, or the LLM)
    workspace_id: WorkspaceId,   // the root its tools, shell, context files and permissions resolve against
    parent_id: Option<Uuid>,     // child channels (workers, /spawn)
    kind: ChannelKind,           // Root | Worker
    provider: Option<String>,    // the agent's own model settings — not the user's globals
    model: Option<String>,
    scene: Option<String>,
    approval: ApprovalPolicy,    // Ask | Allow | Deny — how this channel answers its own gates
    leaf_id: Option<u64>,        // the active branch tip
    created_at, updated_at, last_active_at,
}
```

and the two axes that used to be implicit:

- **Stored vs hosted.** Every channel is durable. A channel is *hosted* while the server runs its
  core task: a turn in flight, a queued steer, a pending permission ask, a live LSP or MCP manager.
  When nothing is happening and no client is attached, the host quiesces — the core task is dropped,
  its persisted state stays — and attaching revives it. This is Autolith's stored/hosted participant
  distinction, and it is what makes "a turn I started an hour ago" true across a TUI restart.
- **Views vs the channel.** A client attaches a *view* to a channel. Exactly one view **controls**
  it (owns its input, answers its asks); any number **watch** it read-only. A view is client state —
  scroll position, strip order, draft — so it is stored per client, not per channel.

The user-visible consequences, which are the point of the whole exercise:

- Closing a tab no longer stops the agent (`/detach`). It stops *watching* it.
- Reopening the TUI restores the strip, because the strip is durable per client.
- `/sessions` and the tab strip are the same list seen two ways: the durable catalogue (everything in
  this workspace, everything ever) and this client's open views.
- A second terminal can watch what the first is doing, and cannot type into it.
- `/new` (a new conversation) and `/newtab` (a second agent) were two answers to "I want another
  thing"; now they are "create a channel" and "open a channel", and creating one may or may not
  attach a view immediately.

## Borrowed from Autolith, and what is not

Taken, with credit:

- **The world server owns the agents and has no terminal.** Channels outlive their terminal clients.
- **A catalogue over durable index + host status** drives the picker and the sidebar: newly hosted
  channels appear before their first durable record; durable metadata wins.
- **Hosted vs stored**, quiescing with idle time (`:channel-idle-minutes` there) rather than a
  server-wide idle timeout.
- **Client roles**: a view says it controls or watches; a watcher is not laid out for, is asked
  nothing, and its input is refused. Detach is announced, not inferred from a killed socket.
- **Approvals offered to every approving client at once**; one answer settles the ask.
- **Channel identity**: a readable name, `@`-mentionable, with children that are channels too, and
  per-channel model, reasoning effort, and permission mode.
- **The workspace recorded on the channel** and used when it reopens, so a channel listed under a
  repo keeps working from that repo.
- **Version tolerance**: "client and server may be of different versions, and neither may fail
  because of the other. Each side reads the fields it knows in a packet and ignores the rest, drops
  a packet of a kind it does not know, and skips a packet it cannot decode at all."

Deliberately **not** taken: Autolith's **server-side presentation**. There the channel owns a
`channel-presentation`, changes travel as styled UI operations, and each client re-lays-out the
replayed log at its own width. Shuvarie renders client-side from the first line of code; `App` and
the session screen are the TUI. Moving presentation into the server would be a rewrite of both, and
it is not needed — see [Replay is free](#replay-is-free).

What we get from the split instead: the client keeps its renderer, its caches, its popups, its
themes; the server keeps ownership of *what is true about the channel*.

## Why the seam is already there

The tab work was the expensive half of this. `docs/designs/agent-tabs.md` describes a core that
stopped reading the process for itself: the workspace root arrives through
`Permissions::workspace_root`, tool paths resolve against it, `run_shell` starts there, context
files load from it, and the store is opened per workspace (`CoreSpawner::spawn`, `src/spawn.rs:134`).
Nothing in `shuvarie_core::run` touches `std::env::current_dir()` any more.

A server asked to host a channel for `/home/me/proj` therefore needs no `chdir` and no per-request
process state; it needs the arguments `CoreSpawner` already computes. The split lands on the
boundary the TUI already has:

```
   TUI (client)                                    daemon (server)
   ─────────────                                   ───────────────
   App ─ Command ─▶ cmd_tx ─┐                      ┌─▶ ChannelCatalogue (durable)
                             ├─ socket ─▶ IPC ─────┤   ChannelHosts   (live core tasks)
   App ◀ Event ◀─ event_rx ─┘                       └─▶ Views (attached clients)
                                                         ├─ Store (one global DB, cloned per channel)
                                                         ├─ LSP / MCP managers
                                                         └─ tools (fs, shell, web)
```

`Command` and `Event` are the wire. On the client, `Cores` (`src/tui.rs:110`) becomes `Views` and
`CoreHandle` keeps its shape (`cmd_tx`, `event_rx`, `root()`, `shutdown()`); the staging model,
`apply_to_tab`, and every handler in `App` keep working — `TabId` is simply replaced by the
`ChannelId` it always stood for. The interesting code does not move.

## Replay is free

Autolith keeps a bounded log of presentation operations so a late client can replay the transcript.
Shuvarie does not need one, because its transcript is **materialized**, not an op stream: the
channel row plus its messages *are* the current state.

A client that attaches today already does this: `Command::LoadSession` → `Event::SessionLoaded`
carries the whole loaded conversation, and the screen is rebuilt from it. So:

- **Attach** answers with identity and the *epilogue only* — what is not in the database:
  ```rust
  pub struct ChannelSnapshot {
      pub channel: ChannelSummary,     // id, name, title, workspace, parent, kind, approval
      pub hosted: bool,                // a core task is running
      pub busy: Option<BusyState>,     // streaming, which tool, queued steers, pending compaction
      pub asks: Vec<PendingAsk>,       // permission asks and questions awaiting an answer
      pub generation: u64,             // bumped on every durable write worth reloading for
  }
  ```
- The client then sends `LoadSession { channel }` exactly as it does at startup, and the transcript
  arrives the ordinary way.
- A client that reattaches after a dropped socket compares `generation` with what it last saw and
  reloads only if it moved.

That is the whole replay story, and it is smaller than the op log it replaces.

## The wire

### The IPC stack: `interprocess` at the door, `ipc-channel` in the rooms

Two crates, because each is right for one half of the problem and wrong for the other:

| | `interprocess` 2.4 | `ipc-channel` 0.23 |
| --- | --- | --- |
| Shape | a byte stream, like a socket | typed channels, like `mpsc` |
| Many clients | `Listener` + `Incoming` | **no** — `IpcOneShotServer::accept` takes exactly one connect |
| Framing | none; the bytes are ours | its own, `postcard` |
| Sending a channel over a channel | — | `IpcSender` / `IpcReceiver` are `Serialize` |
| Select over many | — | `IpcReceiverSet` |
| Big payloads | write bytes | `IpcSharedMemory`, no copy |
| Async | `tokio` feature, `AsyncRead` / `AsyncWrite` | `async` feature, but receivers are blocking and `!Sync` |
| MSRV | 1.75 | 1.86 |

The one-shot restriction is why both are needed: a daemon serving several TUIs cannot accept its
clients through `IpcOneShotServer`, and a hand-framed byte stream cannot hand a typed stream back.
So **`interprocess` is the front door and `ipc-channel` is the rooms.**

The front door is one `interprocess::local_socket::Listener` at `socket_path()`: a Unix domain socket
on Unix, a named pipe on Windows, an abstract-namespace name where a filesystem path would not fit —
and `interprocess` inserts no framing of its own, so the handshake, catalogue, status, `Shutdown` and
errors travel there as length-delimited JSON. That is the control plane, and it stays `jq`-able.

The rooms are per attachment. One constraint shapes the handshake: `IpcSender`'s `Serialize` impl only
records the descriptor in a thread-local that `IpcSender::send` collects and passes out of band
(`src/ipc.rs`, `OS_IPC_CHANNELS_FOR_SERIALIZATION`), so a channel end **cannot** travel through
`serde_json` on the front door — it would serialize as a dangling placeholder. A one-shot *name* can.
Hence:

1. Client → front door: `Attach { channel, role, events: <one-shot name the client just created> }`.
2. Server calls `IpcSender::<ChannelWire>::connect(name)` and sends
   `ChannelWire::Hello { commands, snapshot }`, where `commands` is the server's `IpcSender<Command>`
   from an `ipc::channel()` pair whose receiver the server keeps.
3. The client's `accept()` returns `(IpcReceiver<ChannelWire>, Hello)`; it keeps the receiver and the
   embedded `commands` sender, and sends its first `Command` whenever it likes.
4. `Detach` drops both ends, and the server sees `ChannelClosed` on the command channel.

One `ipc::channel()` per direction per (client, channel) attachment, bootstrapped by one string.

Why the shape is worth it, beyond being tidy:

- `IpcReceiverSet` replaces `SelectAll`, and the `(ChannelId, Event)` tagging disappears: the client
  keeps one receiver per attached channel inside the set, and the set says which one fired. Today's
  `Cores { events: SelectAll<BoxStream<(TabId, Event)>> }` becomes `Views { set: IpcReceiverSet }`.
- **One channel per view, not one cloned sender.** `Clone` on an `IpcSender` duplicates the handle to
  the *same* channel; it does not create a second one. So two views on one channel are two
  `ipc::channel()` pairs, and the pump sends each event once per view — O(views) postcard encodings,
  which is the price of the API and fine at the two-or-three views a human actually attaches.
  `Watch` is cheap in *logic* (a watching view simply never sends commands), not in transport.
- `Detach` and a client crash both surface as `ChannelClosed` from the OS, not as a timeout heuristic.
- `LoadAttachmentMedia` returns image bytes, and `IpcSharedMemory` hands them over without a copy.

Not loopback TCP anywhere: a socket in a `0700` directory is the access control, and
`local_socket::PeerCreds` reports the peer's uid/gid/pid, so the Linux hardening is a comparison
rather than a raw `SO_PEERCRED` call. The comparison is `front_door::peer_is_self`, called in the
accept path before a frame is read; see [Phase 5](#phase-5--hardening-and-docs) for its tests.

```rust
fn runtime_dir() -> PathBuf   // $XDG_RUNTIME_DIR/shuvarie[-dev]
                              //   else <data_dir>/run
                              //   else a hashed short path under /tmp when the socket path
                              //        would exceed the 100-byte sun_path budget
fn socket_path() -> PathBuf   // runtime_dir()/server.sock, via ToFsName (a named pipe on Windows,
                              //   a namespaced name when the path would exceed sun_path)
fn lock_path() -> PathBuf     // runtime_dir()/server.lock
fn log_path() -> PathBuf      // data_dir()/server.log
```

`server.lock` is the authority, not the socket file. The daemon opens it and holds an exclusive
advisory lock for its whole life (`std::fs::File::try_lock`), with `{ pid, version, protocol,
started_at }` inside for diagnostics. That is what makes stale-socket recovery correct:
`ECONNREFUSED` on a socket whose lock is *locked* means "starting or wedged, retry"; on a socket
whose lock is *free* means "a crashed daemon, unlink and spawn". Without the lock the two cases are
indistinguishable, and the classic bug is two clients both unlinking and both spawning.

**Directory overrides.** `SHUVARIE_DATA_DIR` and `SHUVARIE_RUNTIME_DIR` must be honoured by
`shuvarie_config::data_dir()` and the runtime-dir resolution. Without them no integration test can
run the server without touching the developer's real database — a phase-0 prerequisite, not a nicety.

#### Why not shared memory (`shmipc`)

[`shmipc`](https://github.com/cloudwego/shmipc-rs) (ByteDance/CloudWeGo, 0.3.0) is the interesting
counter-proposal: a zero-copy transport where payloads are written straight into an `mmap`ed ring and
only process *synchronisation* goes through a Unix socket. Its own numbers, ping-pong against UDS:

| Payload | `shmipc` | UDS | ratio |
| --- | --- | --- | --- |
| 64 B | 1.07 µs | 2.66 µs | 2.5× |
| 4 KiB | 1.02 µs | 3.59 µs | 3.5× |
| 1 MiB | 2.39 µs | 354.70 µs | 148× |
| 4 MiB | 4.82 µs | 2.32 ms | 482× |

Read the shape rather than the numbers: `shmipc`'s time is nearly flat in size, so the win is **bulk
bytes**. That is not our hot path, and four things decide it against us:

- **It is Linux-only.** Shared memory here means `memfd` / `/dev/shm`, and the API is `nix` +
  `std::os::unix` (`Listener::new(DefaultUnixListen, SocketAddr::from_pathname(..), ..)`). This project
  ships Windows (the `nsis/` installer, the `zip` target dependency, `DETACHED_PROCESS` in the
  auto-start plan) and macOS. `shmipc` could only ever be an optional Linux fast path, which means two
  transports, two code paths and two CI stories — the opposite of the single-module transport the
  phase-0 crate exists to keep.
- **Our traffic is coalesced and small.** The pump already batches deltas on a 16 ms tick, so a
  streaming channel costs ~60 unidirectional messages per second of a few hundred bytes each. At the
  UDS number above that is tens of microseconds of CPU per second against a 16.7 ms frame budget.
  Optimising it is noise; a `String` clone in the renderer costs more.
- **The copy that hurts is not the one it removes.** `shmipc` zero-copies the *buffer*; our `Event` is
  a postcard-encoded enum whose deltas decode into owned `String`s. The memcpy it saves is the kernel
  socket write; the allocations it cannot save are in `#[derive(Deserialize)]`. Genuinely removing the
  hot-path copy means a shared arena plus offsets and a borrowed render path — a change to the wire
  *shape*, not to the transport. Do that first if a profile ever asks.
- **The bulk cases are already covered.** `SessionLoaded` is one-shot at attach, and attachment bytes
  already travel as `IpcSharedMemory` — zero-copy inside `ipc-channel`, on every platform, with no new
  dependency. That is `shmipc`'s win, where we have it, without the platform cost.

Maturity says the same: 13 commits, one vendor, 0.3.0 published November 2026 and downloaded ~500
times, breaking changes in both 0.2 (the read API) and 0.3 (`Buf<'shm>`) — plus `tokio = { features =
["full"] }` as a hard dependency, which feature-unification would spread across every crate in this
workspace that has deliberately kept its tokio surface to `macros`, `rt-multi-thread` and `sync`.

**Reconsider when** a real profile shows the event stream is the bottleneck — the trigger, not the
vibes: a coalesced batch saturating a channel's queue at 60 fps with four views attached, or the
appearance of a genuinely bulk hot path (untruncated tool logs streamed to the pane, whole-repo
search dumps). The swap is contained: everything is behind `crates/ipc`'s transport boundary, and
`shmipc`'s byte-stream API (`write_bytes` / `read_chunk` / `read_exact_bytes`) would slot in where the
front door is, with `ipc-channel` kept for the typed routing, `IpcReceiverSet` and its sender-
embedding that `shmipc` has no equivalent for.

One constraint to carry over if it is ever adopted: `shmipc`'s `flush()` only means *enqueued and
woken*, and its close paths are hard closes, so "deliver the last frame, then shut down" needs an
application-level barrier — which is why `Detach`/`Shutdown` acknowledgements live on the control
plane rather than being inferred from a data-plane flush.

### What exists on disk

Four kinds of object, and only the first is long-lived:

| Object | Where | Lifetime |
| --- | --- | --- |
| `server.sock` | `runtime_dir()` | the daemon's. Unlinked on clean shutdown; after a crash, unlinked by whoever wins the lock |
| `server.lock` | `runtime_dir()` | the daemon's, but the *file* outlives it — an unlocked flock is what says "no daemon" |
| one-shot name | `$TMPDIR` (a `tempfile` dir) | microseconds, once per attach: `IpcOneShotServer::new()` → `accept()` |
| the event and command channels | nowhere | anonymous socket pairs owned by `ipc::channel()`, no path at any point |

ipc-channel has no named channels by design: `ipc::channel()` is a socket pair, and sending one end
over another channel passes the descriptor (SCM_RIGHTS on Unix, `DuplicateHandle` on Windows). So the
only filesystem paths in the whole system are the front door and the transient one-shot name.
`find "$TMPDIR" -name 'shuvarie*'` after a session should print nothing; if it prints socket files,
something leaked. Two details belong in code rather than prose: the front door is created with the
process umask, so `chmod 0600` after bind (and assert `0700` on the directory); and the one-shot name
must be created only after `Hello` is accepted, so a refused attach leaves no file behind.

**How a TUI joins.** The socket file is not per client — one file, many connections:

1. `local_socket::tokio::Stream::connect(socket_path())`: an ordinary connect to an existing file.
   Nothing is created, so N TUIs cost N connections and still one path.
2. The accept loop's `Incoming` yields the stream and spawns a control task for it. The socket file is
   untouched.
3. `Hello` → `Welcome` (version, `ServerInfo`), `Catalogue` → the channels this workspace has.
4. The client creates an `IpcOneShotServer` and gets a name in `$TMPDIR`.
5. `Attach { channel, role, events: name }` over the control stream.
6. The server connects, and its first message is `ChannelWire::Hello { commands, snapshot }`.
   `accept()` consumes the one-shot server, so its name is unlinked and gone.
7. From here the control stream is mostly idle — `Status`, `Catalogue`, `Detach`, `Shutdown`,
   errors — while the two anonymous pairs carry everything hot.

**How they talk.** Steady state, with two TUIs attached to two channels in one workspace: two control
streams to one listener, four `ipc::channel()` pairs (two per attachment), and one accept task, one
control task, one pump and two writers per attachment. Nothing on disk changed since the first
client.

| Event | TUI dies cleanly | TUI is killed | server exits | server is `SIGKILL`ed |
| --- | --- | --- | --- | --- |
| Client | `Detach` per channel, then close | fds closed by the kernel | control EOF, `ChannelClosed` on every `recv` | same |
| Server | drops that client's senders, no cancel needed | control EOF + `ChannelClosed` on every command receiver at once → cancel after the grace window | unlinks the socket, releases the lock | stale `server.sock`; the next client's `try_lock` succeeds (the lock died with the process) → unlink → spawn |
| On disk | nothing | nothing | nothing but the log | stale socket file until the next client starts |

**Descriptor arithmetic.** Two socket pairs per attachment, so on the order of four descriptors on
each side, plus one per control stream. A dozen views is a few dozen fds — far below the usual
`RLIMIT_NOFILE` of 1024, but not obviously so once MCP and LSP child processes are counted, which is
why `server status` prints the open-fd count and the attached-view count: a ceiling you can see beats
one you discover as `EMFILE`.

### The control plane

Length-delimited JSON over the front door. Small, cold, and worth being readable.

```rust
pub const PROTOCOL_MIN: u32 = 1;   // the oldest protocol this build still understands
pub const PROTOCOL_MAX: u32 = 1;   // what this build speaks

pub struct ClientHello { pub protocol_min: u32, pub protocol_max: u32, pub client: String, pub pid: u32 }

pub enum Control {
    // client → server
    Hello { hello: ClientHello },
    Catalogue { workspace: Option<PathBuf>, all: bool },   // picker, welcome, sidebar
    CreateChannel { workspace: PathBuf, config: Option<PathBuf>, grants: TrustGrants,
                    startup: StartupPrompt, transient: bool, parent: Option<ChannelId> },
    Attach { channel: ChannelId, role: ViewRole, events: String },  // `events` = a one-shot name
    Detach { channel: ChannelId },
    ImportSession { path: PathBuf },
    ExportChannel { channel: Option<ChannelId>, dest: Option<PathBuf> },
    Status,
    Shutdown { force: bool },

    // server → client
    Welcome { protocol: u32, info: ServerInfo },
    Catalogue { workspaces: Vec<WorkspaceSummary>, channels: Vec<ChannelSummary> },
    Created { channel: ChannelSummary },
    Detached { channel: ChannelId },
    StatusReply { info: ServerInfo },
    Ok,
    Error { message: String },
    ChannelGone { channel: ChannelId, reason: String },    // deleted, or host died
    Notice { message: String },                            // "server shutting down", version drift, …
}
```

`ChannelId` is the durable uuid, not a per-connection handle, so a reattach after a socket drop lands
on the same channel and `Status` can report per-channel state.

`Command` and `Event` are deliberately **not** in this enum. They travel only on the typed channels,
so a stream can never be mistaken for a control reply and the cold control plane never carries the
hot payloads. The typed stream's first message is the handshake that needs to cross both:

```rust
pub enum ChannelWire {
    /// First message on an attachment: the sender back to the server, plus what the
    /// channel is doing right now (see [Replay is free](#replay-is-free)).
    Hello { commands: ipc::IpcSender<Command>, snapshot: ChannelSnapshot },
    Event(Event),
}
```

Postcard, not JSON: `IpcSender::send` calls `postcard::to_stdvec` and passes descriptors beside it,
so postcard is the only codec the typed channels accept.

### Version tolerance

The tolerant half and the strict half differ, and the difference is the codec:

- **Control plane (JSON): tolerant.** `#[serde(default)]` on every field added after the first
  release, so an old client reads a new server's replies and vice versa. An *unknown variant kind* is
  a protocol error rather than a skipped frame — serde cannot skip an unknown variant of a tagged
  enum — so the version negotiated at `Hello` bounds the set of kinds both sides may send.
- **Typed streams (postcard): strict.** Postcard is not self-describing: adding a field to `Event`
  changes the byte layout and the other side fails to decode it, with no `#[serde(default)]` rescue.
  The rule is therefore **same protocol ⇒ same schema**, and a wire change is a `PROTOCOL_MAX` bump
  plus a compatibility arm.
- `Hello` negotiates in `[PROTOCOL_MIN, PROTOCOL_MAX]`. No overlap is the only hard refusal; it names
  both ranges and the fix (`shuvarie server restart`, or `shuvarie update`).
- Same protocol, different binary version: attach, and surface a warning in the status row.
  `shuvarie update` stops a running server, so nobody upgrades into a permanent warning.

Autolith is field-tolerant because it serves many client kinds — a terminal UI, ACP, editors, a web
console. We ship one client binary beside one server binary, so strictness per protocol costs a
compatibility arm and buys a wire that cannot silently desync. Where it does bite — a stale daemon
after an upgrade — stopping it is one command and reattaching is a socket connect.

### Serializing the seam

`Command` and `Event` carry payload types from five crates, none of which derive `Serialize` today:

| Payload | Crate | Note |
| --- | --- | --- |
| `Transcript`, `MessageMeta`, `ModelUsage`, `TreeNode` | `core` | `session.rs` — no serde at all |
| `Skill`, `SkillWarning`, `CustomCommand`, `SceneListEntry` | `core` | `skills.rs`, `custom_commands.rs`, `scenes.rs` |
| `QuestionPrompt`, `AttachmentProbe`, `ClipboardAttachment` | `core` | partly serde already |
| `Model`, `ShellStreams`, `FileChange`, `Attachment`, `TokenUsage` | `llm` | `file_change.rs` / `attachment.rs` partly serde |
| `McpStatus`, `LspStatus`, `DiagnosticInfo` | `mcp` / `lsp` | none |
| `ChannelSummary`, `SearchHit`, `ViewScroll` | `db` | partly serde |
| `ProviderConfig`, `CodemodeEnabled`, `CodemodeMode` | `config` | — |
| `selune::Provider` | external | already `Serialize`/`Deserialize` |

This is the bulk of the mechanical work: mostly `#[derive(serde::Serialize, serde::Deserialize)]`, and
the same derive satisfies postcard, so nothing needs a second set of impls. `#[serde(default)]` is
only meaningful on the JSON half (see [Version tolerance](#version-tolerance)); the postcard half
relies on the protocol bump instead. `jiff` needs its `serde` feature in the workspace dependency;
`postcard` comes in through `ipc-channel` itself.

Three guard rails make this cheap to get right rather than expensive to debug:

1. A test that constructs **one value of every `Control`, `Command` and `Event` variant**, encodes,
   decodes and compares — `Control` through JSON, the other two through postcard (and through
   `ChannelWire` for `Event`, since that is how it travels). A new variant without a serde-clean
   payload fails it.
2. A test that decodes **golden control-plane packets** from the previous release, so JSON tolerance
   is proven rather than asserted.
3. A postcard **layout fixture**: the bytes of a representative `Event` checked in and compared, so
   any change to the hot wire fails a test that says "bump `PROTOCOL_MAX`".

### Backpressure and disconnects

Four hops, each with its own story:

- **Core → pump.** The core still blocks on its bounded 64-slot `event_tx` (`src/spawn.rs:33`). A
  per-channel pump task drains it, so the core's bound is unchanged and a slow client cannot make
  the agent's memory grow.
- **Pump → views.** One `ipc::channel()` per view, so the pump fans out: each view has a small
  bounded outbound queue and its own writer task, and the pump copies the coalesced batch into each.
  A stalled socket therefore fills that view's queue and nobody else's; a queue that stays full past
  the cap is detached, not allowed to grow.
- **View → `IpcSender`.** ipc-channel documents its channels as unbounded with a never-blocking
  `send`; the implementation serializes and then writes to the OS socket, which does block when the
  buffer fills. Either behaviour is safe here because the bounded channel is in front: a blocking
  `send` stops the pump draining and the core feels it; a genuinely queuing `send` can only grow to
  what the pump fed it.
- **Coalescing.** `TokenReceived` / `ReasoningReceived` / `ToolOutput` / `BashOutput` are additive,
  so the pump merges adjacent deltas while its batch is open — flush on a 16 ms tick, at 8 KiB, or
  immediately before any non-additive event, since a batch must never reorder past a tool boundary.
  A batch cap with a dropped-event counter turns a hopelessly slow client into a cancelled
  attachment rather than a growing queue.
- **Client side.** `IpcReceiver` is blocking and `!Sync`, so one `spawn_blocking` reader thread owns
  the `IpcReceiverSet` and forwards into a tokio mpsc the render loop selects on. That thread ends
  when every channel closes, or on an explicit stop signal from the loop — the one new shutdown path
  the TUI needs, and the reason `Views` owns it rather than the `App`.

The `Command` direction stays one message per command; a prompt is never split.

A client that vanishes is noticed twice — the front door's EOF and `ChannelClosed` on every command
channel it held — so the server does what `Cores::close` does for a closed tab
(`docs/designs/agent-tabs.md`): `CancelStream`, let the core reach a persist point, then drop the
sender. Without the cancel a turn keeps streaming — and billing — with nowhere to deliver. A grace
window (a few seconds) distinguishes "the TUI crashed" from "the user hit the socket limit".

**Shared memory.** `LoadAttachmentMedia` is the one reply that is large. Above a threshold (tens of
KiB) it carries an `IpcSharedMemory` and the client `take()`s it into a `Vec<u8>`; below it, inline
bytes. `IpcSharedMemory::deref_mut` is `unsafe`, so nothing mutates one: `from_bytes` on the server,
`take` on the client.

The consequence to keep in mind: `LoadedAttachment` is then not JSON-serializable, which is exactly
why `Event` lives only on the typed channel. The rule is one-way — nothing in `Control` may borrow a
payload from `Event`'s tree.

## Server lifecycle

### Auto-start

Every command that needs the server tries `connect` first:

```
connect ── ok ─────────────────────────────▶ attach
  │ ENOENT / ECONNREFUSED
  ▼
try_lock(server.lock)
  ├─ held ──▶ wait+retry connect (until a timeout)  ──▶ attach
  └─ free ──▶ unlink the stale socket
              spawn `self server run --foreground` (detached, log to log_path)
              wait+retry connect (timeout, watching the child for early exit)
              print the log tail if the child died, else attach
```

Detaching properly: `setsid` through `pre_exec` on Unix, `DETACHED_PROCESS | CREATE_NO_WINDOW` on
Windows, stdin from `/dev/null`, stdout/stderr into `log_path`. The daemon must survive its spawning
client — it is not a child in any meaningful sense — or closing the terminal kills every other
client's channels.

The daemon inherits the environment of whoever started it. One visible consequence:
`provider_env` scanning (`/scan-providers`) and `run_shell` see the **daemon's** environment, not
the TUI's. `ServerInfo::env_fingerprint` (a hash of the provider-relevant variables, never the
values) lets a client notice drift and suggest `shuvarie server restart`; it is implemented in
`crates/ipc/src/compat.rs` and documented in `README.md`. Provider keys belong in
`connections.kdl` or in the environment the daemon was started with; both are documented.

### Quiescence, not a server idle timeout

A host quiesces when it has had no controlling client, no in-flight turn and no pending ask for
`channels { idle-minutes }` (default: never, for a desktop; settable to something small on a
laptop). Quiescing drops the core task and its LSP/MCP managers, keeps the channel row and its
messages, and is invisible except that the next turn pays startup again. This replaces the earlier
plan's "should the daemon exit on its own": the daemon is cheap when its channels are quiesced, and
the knob belongs to channels, not to the process.

### CLI

New `CliSubcommand` variants (`src/cli.rs:46`):

```
shuvarie                      # attach the most recent channel in this workspace, or create one
shuvarie open [ID|NAME]       # attach a specific channel; no argument = most recent here
shuvarie channels [--all]     # list channels (durable catalogue, not views)
shuvarie server start [--foreground]
shuvarie server stop [--force]
shuvarie server status
shuvarie server restart
shuvarie migrate [--dry-run] [--source <dir|db>]… [--prune]
```

- `-s/--session` becomes `--channel <ID|NAME>`, keeping `-s` as a hidden alias.
- `-c/--current` stays and means "the most recent top-level channel in this workspace" — the same
  thing `shuvarie open` with no argument does.
- `server start` is idempotent: already running means "reported", not "error".
- `server stop` cancels in-flight turns first and reports how many it interrupted. A turn's
  committed messages are already persisted per message, so only in-flight tokens are lost.

### The slash surface

| Now | Becomes | Why |
| --- | --- | --- |
| `/new` | `/new [path]` — create a channel and attach | one verb for "another thing" |
| `/newtab [path]` | alias for `/new` | kept so muscle memory survives |
| `/closetab` | `/detach` — stop watching, leave the channel hosted | the semantic change, stated plainly |
| `/sessions` | `/channels` (alias `/sessions`) — the durable catalogue | was the same list all along |
| — | `/open <id\|name>` — attach an existing channel | the other half of `/detach` |
| — | `/kill-server [--force]` | asked for |
| `/title`, `/scene`, `/variant`, `/model` | unchanged, now per channel | they always were |

`parse_command` (`src/tui/commands.rs:421`) matches one `slash_name()` per action, so aliases need
either a second name per action or a small alias table consulted before the scan; the table is the
cheaper of the two and keeps `slash_name()` the canonical spelling.

`/kill-server` reuses the quit path in `App::run_command` (`src/tui/app.rs:3412`): save the view
state for **every** attached channel (not just the visible one, the rule `save_scroll` already
follows), emit `AppEffect::KillServer { force }`, and let the loop send `Shutdown` and await `Ok`.
If no answer arrives within a grace window (2 s), read `pid` from `server.lock`, `SIGTERM`, then
`SIGKILL`, and exit reporting that the daemon had to be killed. Confirm only when an agent is busy —
"kill the server with three channels mid-turn" is the one case the user might not have meant.

## What lives where

| Concern | Client | Server | Note |
| --- | --- | --- | --- |
| Terminal, rendering, input, theme | ● | | |
| Channel view state (scroll, strip order, draft) | ● | | persisted per client, so it survives a restart |
| Popups, pickers, composer | ● | | |
| Trust prompt and `trusts.kdl` write | ● | | decided before creating a channel, sent as `grants` |
| Git branch/status reads, `HEAD` watch | ● | | local worktree, no DB |
| Clipboard image read | ● | | *moves* — see below |
| Agent loop, tools, `run_shell` | | ● | |
| Channel host lifecycle, quiescence | | ● | |
| Store (the one global DB) | | ● | |
| LSP / MCP child processes | | ● | |
| `config.kdl` / `connections.kdl` writes | | ● | client re-reads on `ConfigSaved` |
| Selune catalog | ● | ● | both load it; the on-disk cache is shared |

Two rows are genuine changes of behaviour rather than moves:

- **Clipboard.** `AttachClipboard` (`crates/core/src/command.rs:154`) runs
  `crates/core/src/clipboard.rs:fetch_image` inside the core, which after the split is the daemon —
  a process that may have no display and no `WAYLAND_DISPLAY`. So `fetch_image` becomes `pub`, the
  TUI reads and stages the image itself, and the staged path enters `SendMessage.attachments` like
  any other attachment. The server reads an absolute temp path, which it already supports.
- **Scroll.** `sessions.scroll_sticky/turn/row` are per-channel today, which is already wrong for
  two views at different widths and becomes obvious once a second client can attach. They move to
  `channel_views`.

`AttachmentsProbed`, `SearchAttachments` and `ListDirectories` stay server-side: workspace-relative
filesystem work on the same machine, and the walk cache wants to live next to the core that already
has it. Over a unix socket they cost microseconds; if `/attach` typing ever feels it, they can move
to the client the way the clipboard did.

Permissions are unchanged in mechanism but cross the wire: `Event::PermissionRequested` out,
`Command::PermissionDecide` back. **The client is the trust authority** for a workspace it creates a
channel in — the server runs a channel under whatever `TrustGrants` the creating client sends and
records nothing. The socket, in a `0700` runtime directory, is the security boundary; that is the
sentence to write in the docs and to enforce in the accept path. An ask is **channel state**, so:

- every controlling view is offered it, and the first answer settles it for all;
- a channel with no controlling view does not hang forever: it follows its `approval` policy
  (`Ask` waits for a client, `Allow`/`Deny` answer from the policy), which is the same shape as
  `cli::PermissionHandle` and reuses it.

## The data model

### Why local databases go away

`db { global-store }` is opt-in today because one process owns one workspace's DB and
`session-dir.kdl` plus `purge_orphans` (`crates/db/src/store.rs:436`) paper over the seams. A server
of channels makes every seam a bug: a channel's identity must not depend on which directory a
process was in; the catalogue wants "everything that exists", and with N local DBs there are N
disjoint answers; migrations would run per DB; and multiprocess WAL exists only because several
processes write one file.

So: **`<data_dir>/data.db` is the only store.** `db { global-store }` is deprecated (parsed, warned
about once, ignored). `db { path "<file>" }` replaces it for the rare user who moves the file.
`--transient` keeps working: "give this channel an in-memory store".

### Schema

```rust
#[derive(Debug, toasty::Model)]
pub struct Workspace {
    #[key] #[auto(uuid(v7))] pub id: uuid::Uuid,
    /// Canonicalized workspace root; unique, so a path always names one row.
    #[unique] pub path: String,
    /// Display name (the root's basename), kept so a moved project is readable.
    pub name: String,
    #[auto] pub created_at: jiff::Timestamp,
    /// Newest channel activity here; drives "recent projects".
    pub last_used_at: jiff::Timestamp,
}

#[derive(Debug, toasty::Model)]
pub struct Channel {            // was `Session`
    #[key] #[auto(uuid(v7))] pub id: uuid::Uuid,
    #[unique] pub name: String,               // "brisk-falcon"
    pub title: String,
    #[index] pub workspace_id: uuid::Uuid,
    #[belongs_to(key = workspace_id, references = id)] pub workspace: toasty::Deferred<Workspace>,
    #[index] pub parent_id: Option<uuid::Uuid>,
    #[belongs_to(key = parent_id, references = id)] pub parent: toasty::Deferred<Channel>,
    pub kind: ChannelKind,                    // root | worker
    pub provider: Option<String>,
    pub model: Option<String>,
    pub scene: Option<String>,
    pub approval: ApprovalPolicy,             // ask | allow | deny
    pub leaf_id: Option<u64>,
    #[auto] pub created_at: jiff::Timestamp,
    #[auto] pub updated_at: jiff::Timestamp,
    pub last_active_at: jiff::Timestamp,
    #[has_many] pub messages: toasty::Deferred<Vec<Message>>,
}

/// One client's view of one channel: what the client owns, not the channel.
#[derive(Debug, toasty::Model)]
pub struct ChannelView {
    #[key] #[auto] pub id: u64,
    #[index] pub channel_id: uuid::Uuid,
    #[belongs_to(key = channel_id, references = id)] pub channel: toasty::Deferred<Channel>,
    /// The install's client id (`<data_dir>/client-id`), so two terminals share a strip.
    #[index] pub client_id: String,
    /// Position in the strip; `Alt+1..9` indexes it.
    pub position: u32,
    pub scroll_sticky: bool,
    pub scroll_turn: Option<u64>,
    pub scroll_row: Option<u64>,
    pub last_seen_at: jiff::Timestamp,
}
```

`UNIQUE(client_id, channel_id)` via the migration's SQL if Toasty's model macros cannot express it.

`messages`, `tool_calls`, `message_embeddings`, `message_attachments` and `attachment_blobs` are
otherwise unchanged; `session_id` becomes `channel_id`.

What dies:

- `dir_map.rs`, `SESSION_DIR_MAP_FILE`, and `session-dir.kdl` — a sidecar pretending to be
  relational data. `claim_session` / `unclaim_session` / `sessions_for` become a column.
- The "reverse hygiene" half of `purge_orphans`, and `purge_orphans` itself: a channel always names
  its workspace. What remains is an explicit `server vacuum` / `migrate --prune` that drops channels
  whose workspace root no longer exists, run on request instead of on every open.
- `session_locks` (`crates/db/src/store.rs:1739`, a raw `CREATE TABLE IF NOT EXISTS` plus a 30 s
  heartbeat), `Store::with_client_id`, `SESSION_LOCK_TTL_MS`, `SESSION_LOCK_HEARTBEAT_MS`. One
  server hosts a channel, so ownership is an in-memory `HashMap<ChannelId, HostId>`.
  `ChannelSummary::in_use` stays — the picker's "in use" chip is still meaningful — computed from
  the registry.

### Naming

`name` is a readable two-word handle in the spirit of Autolith's `prezdivka`, and it is **derived
deterministically from the channel uuid** rather than assigned at creation: `hash(id) → (adjective,
noun)`, drawn from a fixed list, with the stored column winning if two ever collide. Consequences
worth the trick: legacy rows get the name they would have had, so the migration needs no
bookkeeping; retries are free; and a handle is greppable in logs forever.

`@name` addressing and channel-to-channel messages are *out of scope for the first landing* — but
the schema is what makes them possible later, and worker subagents are already child channels in all
but name.

## Migration

### `shuvarie migrate`

Existing installs have one `<root>/.shuvarie/data.db` per workspace, each with its own
autoincrement message ids. `migrate` folds them into the global DB.

- **Discovery**: every root in `trusts.kdl` and `session-dir.kdl`, the cwd, plus explicit `--source`
  arguments (a workspace dir or a DB file).
- **Never mutate a source.** Opening a legacy DB runs `MIGRATIONS.apply` (`store.rs:359`), which
  would upgrade it in place — so copy the file to a temp path, open the copy, read it. `--prune` is
  the only mode that touches the original, and it renames (`data.db` → `data.db.migrated-<ts>`)
  rather than deletes.
- **Reuse the importer.** `load_session` → `SessionFile::from_stored` → `hydrate_attachment_blobs`
  → `import_session` already remaps `u64` message ids and their `parent_id` / `leaf_id` /
  `tool_calls.message_id` / `message_embeddings.message_id` references. The hard part is written and
  tested; `ChannelFile` is the same format with `name`, `workspace` and `parent` added.
- **Idempotency.** `import_session` (`store.rs:809`) preserves a session's uuid unless the row
  exists, in which case it mints a fresh one — right for a user-facing import, wrong for a
  re-runnable `migrate`, which would duplicate history on a second pass. Add
  `import_channel_if_absent -> Result<Option<Uuid>>` (skip when the id is present) and use it here.
- **`--dry-run`** prints, per source: channels found, already present, messages, tool calls,
  attachments and blobs to be written. This is the acceptance test a nervous user runs first.
- **Concurrency**: `migrate` refuses to run while a server is up (it wants the same file and the
  same lock) and says `shuvarie server stop` first.
- **Zero-ceremony path**: the server, asked to create the first channel in a workspace that still
  has a legacy local DB, imports that one workspace and logs it — with `db { auto-migrate false }`
  to opt out. Otherwise the first launch after the upgrade silently loses every channel.

`crates/db/src/bin/gen-migration.rs` (the Toasty schema-diff generator) keeps its job; it was
renamed from `migrate` so prose about "the migrate command" is unambiguous.

## The client-side shape

`Cores` becomes `Views`:

```rust
struct Views {
    control: ControlClient,                 // the front door: catalogue, status, attach, shutdown
    events: IpcReceiverSet,                 // one receiver per attached channel, on a reader thread
    branches: SelectAll<BoxStream<'static, ChannelId>>,
    live: HashMap<ChannelId, LiveView>,     // attached channels: role, senders, stop signals
}

struct LiveView {
    channel: ChannelId,
    role: ViewRole,
    commands: ipc::IpcSender<Command>,      // came back inside `ChannelWire::Hello`
    stop_watch: Option<oneshot::Sender<()>>,
}
```

The `events` set is owned by a `spawn_blocking` reader thread (see
[Backpressure and disconnects](#backpressure-and-disconnects)) which hands the render loop a tokio
mpsc; `Views` holds the sending half of that and the stop signal, so dropping a view closes its
receivers and the thread retires with them.

`App` keeps one screen slot with the same staging invariants (`stage`/`park`/`restore`,
`apply_to_tab` → `apply_to_channel`); the difference is that a parked view's state is *also*
persisted, so a crash costs a scroll position, not an agent. `tabs.rs` becomes the strip of views:
same widget, durable order, and one new marker for "has a pending ask".

The three effects change names, not shape:

- `AppEffect::Detach { channel }` → the loop sends `Detach`, drops the view's receivers, and replies
  `Detached`; the channel keeps hosting.
- `AppEffect::CreateChannel { path }` → `CreateChannel`, then the attach handshake, replying
  `Created` + `ChannelWire::Hello` (or `ChannelCreateFailed`).
- `AppEffect::KillServer { force }`.

The guards in `docs/designs/agent-tabs.md` carry over unchanged (`SessionsLoaded`, `SessionTree`,
`SearchResults` dropped while a channel is staged), except that "the foreground channel" is now
whichever view controls the slot rather than whichever tab is active.

## How it landed

Six phases, in the order they shipped. Each ended green on `cargo build`, `cargo test`, `cargo
clippy --all-targets` and `cargo fmt --check`, and left the tree shippable. The order put the
database work ahead of the process split: the global DB worked first (via the `global-store` flag),
and only then did the process boundary move.

The phase list is kept as written — including the items each phase found it had to add — because it
is the only record of why the sequence is what it is. What actually shipped is the *Landed* notes
under each heading.

### Phase 0 — foundations (no behaviour change)

1. `SHUVARIE_DATA_DIR` / `SHUVARIE_RUNTIME_DIR` overrides in `shuvarie_config`, so every later test
   runs against a temp dir instead of `$XDG_DATA_HOME`.
2. Serde on the wire payloads (the table above), `jiff`'s `serde` feature, the per-variant round-trip
   through both codecs, the golden control-plane packets, and the postcard layout fixture.
3. New crate `crates/ipc` (`shuvarie-ipc`) over `interprocess` (feature `tokio`) and `ipc-channel`:
   `Control` and `ChannelWire`, the protocol range, the length-delimited JSON codec for the front
   door, path discovery, the lock file, the attach handshake (one-shot name out, `ChannelWire::Hello`
   back with the command sender embedded), and the `PeerCreds` check. Tests cover both codecs, an
   end-to-end attach/detach over a real listener in a temp runtime dir, stale-lock detection, and a
   socket path that would exceed `sun_path`.

**Checkpoint**: `shuvarie` behaves exactly as before; `shuvarie-ipc` is tested for everything it will
be trusted with.

### Phase 1 — one global database, and it is made of channels

1. `Workspace`, `Channel` (was `Session`), `ChannelView`, `ApprovalPolicy`, `ChannelKind`, and
   `messages.channel_id`; migration `0001_channels.sql` backfilling `session-dir.kdl` into
   `workspaces` rows and deriving `name` from each uuid. `session_locks` is **kept** in this phase.
2. `Store::for_workspace` → `Store::global()` + `Store::open_workspace(path) -> (WorkspaceId,
   Store)`; `dir_map.rs` deleted; `list_sessions` → `list_channels(scope)`; scroll moves to
   `channel_views`.
3. The mechanical rename, as its own reviewable commit: `db::Session` → `Channel`,
   `core::Session` → `Transcript`, `SessionFile` → `ChannelFile`, `StartupSession` →
   `StartupChannel`, `TabId` → `ChannelId`, `Tab` → `View`. No behaviour change, so the diff is
   `sed`-checkable.
4. `shuvarie migrate` with `--dry-run`, `--source`, `--prune`, `import_channel_if_absent`.
5. Config: `db { path }`, `global-store` deprecated with a warning.
6. `-c/--current` and `export` scoped to the workspace; `/sessions` gains an "all workspaces" scope.

**Checkpoint**: a user who sets nothing gets one global DB, keeps every channel, and sees the same
list in every view. Cross-process exclusion still works, because `session_locks` is still there.

#### Landed, and what it settled

Everything above landed except the two purely cosmetic halves of item 3: `core::Session` →
`Transcript` and `Tab` → `View` are still pending (a `sed` on `Tab` also hits `KeyCode::Tab`, so it
needs a surgical pass, not a word-boundary one). Choices worth recording, because they differ from
the sketch above:

- **The workspace id lives on the `Store`, not in a returned tuple.** `for_workspace(root, &DbConfig)`
  keeps every existing call site's shape and exposes `workspace_id()` for the one caller that wants
  it. `db { path }` resolves against the data dir; `global-store` still parses, warns, and does
  nothing.
- **The sidecar is adopted in Rust, not in SQL.** `0001_channels.sql` creates `workspaces` and gives
  every migrated channel the unclaimed workspace; the first open then reads `session-dir.kdl`, writes
  the claims as `channels.workspace_id`, and *renames* the file to `session-dir.kdl.migrated-<ts>`.
  Names are backfilled the same way, from each channel's id.
- **Opening never destroys data.** `purge_orphans` is gone; a channel whose project vanished stays
  until `Store::vacuum()` (`migrate --prune` today, `server vacuum` later).
- **`session_locks` is dropped by the migration rather than carried.** The locks are a 30 s
  heartbeat; the table is created fresh on open, so a stale table has nothing worth preserving.
- **`migrate` copies the `-wal` and `-tshm` companions.** A connection that closed without
  checkpointing leaves the rows in the WAL, so copying `data.db` alone reads an older state than the
  user last saw — the first version of the command did exactly that, and a test caught it.

Still open: `toasty/snapshots/0001_channels_snapshot.toml` (only the `toasty-cli` diff helper reads
it), and a fixture test that upgrades a *populated* pre-migration database — today the
`INSERT … SELECT` is exercised against an empty `sessions` table only.

### Phase 2 — the split

1. New crate `crates/server` (`shuvarie-server`): the `interprocess` accept loop,
   `Hello`/`Status`/`Catalogue`, the catalogue (DB) and host registry (core tasks),
   `CreateChannel`/`Attach`/`Detach`, one event pump per channel with delta coalescing, `Shutdown`.
2. The server entry point: `shuvarie server run --foreground` plus detached auto-start.
3. `src/spawn.rs` becomes the client half: `CoreHandle` keeps its shape over an attachment's
   `IpcSender<Command>` and `IpcReceiver<ChannelWire>`; `Cores` → `Views`, whose `SelectAll` becomes
   an `IpcReceiverSet` on a reader thread. The diff should be confined to `spawn.rs`, `main.rs`,
   `tui.rs`'s loop wiring, `app.rs`'s three effects, and the new `AppEffect::KillServer`.
4. `shuvarie server start|stop|status|restart`, `shuvarie open`, `shuvarie channels`.
5. `/kill-server`, `/detach`, `/open`, `/channels`, with `/newtab`/`/closetab`/`/sessions` as
   aliases.
6. Clipboard read moves to the client.
7. Attach roles: `Control` vs `Watch`, refused input for watchers, one controller per channel.

This phase cannot be split further without shipping a broken intermediate: a client that can talk to
a server but still spawns in-process gives two owners per channel and two databases to reconcile.

**Checkpoint**: two terminals, two workspaces, one daemon; `/detach` leaves a turn running and
`/open` finds it; a second terminal can watch and cannot type; `kill-server` leaves no process
behind.

#### Landed so far: the daemon side

The phase split cleanly into two halves, and only the first is in. What exists now:

| Piece | Where | What it does |
| --- | --- | --- |
| the front door, framing, paths | `crates/ipc` | one socket, length-delimited JSON, `sun_path` fallback, `0700`/`0600` tightening, peer-uid check |
| `server.lock` | `crates/ipc/src/lock.rs` | the authority on "running vs crashed vs starting" |
| the control plane | `crates/ipc/src/control.rs` | `Control`, protocol range, negotiation, golden packets |
| the typed stream | `crates/ipc/src/wire.rs` | `ChannelWire`, `ChannelSnapshot`, pinned postcard layout |
| the catalogue | `crates/server/src/catalogue.rs` | one unscoped store, workspace + channel listings |
| the host registry | `crates/server/src/registry.rs` | in-memory ownership; replaces `session_locks` |
| the pump | `crates/server/src/pump.rs` | 16 ms / 8 KiB delta coalescing, per-view fan-out |
| the connection | `crates/server/src/connection.rs` | hello, catalogue, create, attach, detach, shutdown |
| lifecycle | `crates/server/src/lifecycle.rs` | foreground serve, lock, `status`, `stop`, `Client` |
| CLI | `src/cli/server.rs` | `server start\|stop\|status\|restart`, `channels`, detached spawn, lock-aware auto-start |

Verified by ten integration tests that run the daemon over a real socket in temp dirs
(`crates/server/tests/daemon.rs`): handshake and status, cross-workspace catalogue, attach →
snapshot → streamed events, watch-versus-control, one-controller-per-channel, detach keeps
hosting, honest `status` with nothing running, shutdown unlinking the socket, a second daemon
refused, two daemons coexisting. Plus a CLI smoke test: `start` → `status` → `channels` → `stop`,
and a `SIGKILL`ed daemon recovered by the next command (the socket file remains, the lock is
free, the next client unlinks and respawns).

Things that were not obvious and are now in the code:

- **The command direction is a proxy.** The core takes a `tokio::mpsc::Receiver<Command>`, not an
  `ipc::IpcReceiver`, so `ChannelWire::Hello`'s `commands` sender is one the server creates, and
  a spawned forwarder copies its messages into the core's mpsc. That is also where a `Watch`
  view's input is dropped — server-side, so a buggy client cannot type by ignoring its snapshot.
- **`IpcOneShotServer::accept` blocks**, and it blocks the thread it runs on, which deadlocks a
  single-threaded test whose daemon shares the runtime. Tests that call it use
  `flavor = "multi_thread"` plus `block_in_place`. The client half has the same constraint: that
  is why `Views` needs a `spawn_blocking` reader thread rather than a `select!`.
- **`&'static str` fields cannot cross the wire.** `Skill::builtin` and `McpStatus::transport`
  became `String` (and `Option<String>`); a deserializer cannot invent a `'static` borrow.
- **A daemon must be handed its data dir.** `HostSpawner` resolves `Store` through the data dir
  the daemon started with; re-resolving per host made a test daemon write to the developer's real
  database. Caught by making the daemon's directories explicit (`Dirs`) instead of ambient.
- **The postcard fixture earns its keep.** `Event::ModelsError` is discriminant **2**, not 1 — a
  hand-written first attempt got it wrong, and only running it showed the shape.

Not done, and the reason the checkpoint is not met: the client half. `src/spawn.rs` still spawns
cores in-process, so `Cores`, `/detach`, `/kill-server`, `/open`, `shuvarie open` and the clipboard
move all wait for it. Until then a TUI and a daemon can both host the same channel, which is
exactly the two-owners state the phase exists to remove — so the daemon is not wired into the TUI's
launch path yet, only onto the command line.

#### The client half landed

`spawn.rs` no longer spawns anything. `CoreSpawner::spawn` attaches: it connects (auto-starting the
daemon), resolves the channel, performs the one-shot handshake, and hands back the same
`CoreHandle` shape — a tokio command sender and a tokio event receiver — with two blocking tasks
behind it. Everything above that module is unchanged, which was the point of keeping the shape.

`Cores` is now `Views`, and the rename is the semantic change: closing a tab **detaches** a view.
The agent keeps running, `/closetab` is `/detach`, and the canonical name says so (the old names
survive in an alias table rather than as second spellings, so `slash_name` stays the one name the
menus print). `/kill-server` stops the daemon after persisting every attached channel's view state,
and confirms only when an agent is busy. The clipboard read moved to the client, because after the
split `clipboard::fetch_image` would run in a process with no display.

Five client tests run against a real daemon on a temp socket: attach and both traffic directions,
`-c` resuming, name resolution, a duplicate controller refused, and an acknowledged shutdown. A
live check covers the rest: two workspaces, one daemon, one catalogue, correctly scoped listings.

**The bug this phase existed to find, and did.** The first headless run printed a whole reply and
then died with `DeserializeBadOption`. `TokenUsage` — `riglite`'s `Usage` — carries
`#[serde(skip_serializing_if = "Option::is_none")]` on its fields, plus
`skip_serializing_if = "Not::not"` on a bool. That is harmless in JSON and fatal in postcard: a
non-self-describing codec has no field names, so a skipped field writes nothing and the decoder
reads the *next* field's bytes as this one's tag. The turn's terminal event therefore never
decoded, and the client saw a dead stream instead of a finished answer. The same pattern was in
`ModelInfo` (the model picker) and `DiffLine.edits` (every diff). Fixed by dropping the attribute —
`#[serde(default)]` alone still lets a JSON producer omit the field.

Which is a story about the guard rail, not just the bug: the round-trip test existed but only
covered `Pong` and two variants, so it proved nothing about the types that actually travel. It now
round-trips the seam's payload types — `TokenUsage` with mixed present/absent fields, `StreamDone`,
`TurnMeta`, `ToolFinished`, `ModelsLoaded` — through postcard. **Any type added to `Command` or
`Event` belongs in that test**, and a `skip_serializing_if` anywhere in the tree is a bug.

Two smaller real bugs the live run surfaced:

- **`channel_name` was nearly constant.** It indexed the first two UUID bytes, and a v7 UUID starts
  with a 48-bit millisecond timestamp — so `bytes[0]` changes about once a minute and every channel
  created in the same minute got the same adjective. Two channels in a row were both
  `quiet-lattice`. It now mixes all sixteen bytes, with a test that eight channels give eight
  (mostly) distinct handles.
- **A refused attach hung the client.** When the daemon declines an attach it replies and never
  connects, so the client's `IpcOneShotServer::accept` waited forever. The reply is now read
  *first*, which is safe because the daemon sends `Hello` before its reply and `IpcSender::send`
  never waits for a reader. The regression test asserts a refusal returns.

Still open from this phase: `/open` and `shuvarie open` (the lookup exists — `cli::resolve_channel`,
tested — but nothing attaches from it yet), watch-mode views in the TUI (the server supports them
and refuses a second controller, tested), and quiescence.

#### Checkpoint met

The last three items landed:

- **`/open <id|name>` and `shuvarie open [CHANNEL]`** attach to a channel that already exists. They
  are deliberately *not* the same scope as `--channel`: the flag names a channel of the directory
  you are standing in, while `open` reaches the whole catalogue, because opening another project's
  channel is the reason the subcommand exists. A handle that matches nothing, or matches more than
  one channel (handles are derived from ids and can collide), is an error rather than a guess.
  `shuvarie open` with no argument means "the most recent here", the same as bare `shuvarie`.
- **Watch mode.** A view attaching to a channel that already has a controller joins as a `Watch`
  rather than failing: same events, same history, no composer. The fallback lives in
  `CoreSpawner::attach`, so `/open` and `shuvarie open` both get it without knowing about roles.
  The composer refuses edits at one point (`TextAreaMessage::is_edit`, a negative list so a new
  editing message is refused by default) and says why in its placeholder; navigation, selection
  and copy still work, so a watching client can read the transcript properly. The server drops a
  watcher's commands regardless, which is what makes this a property of the daemon rather than of
  the client.

Verified: seven `spawn::tests` against a real daemon (attach both directions, `-c` resuming, name
resolution, duplicate controller refused, watch-mode join, cross-workspace `open_named`, shutdown
acknowledged), a read-only-composer unit test, and a live check of `shuvarie open` by name from a
different workspace.

Two bugs this step caught, both in code written earlier in the phase:

- **`CommandAction::ALL` was stale.** The array's length is part of its type, so adding `OpenChannel`
  to the enum without adding it to `ALL` left the slash menu (built from `ALL`) a command short.
  Two `tui::slash` tests failed on a count, which is exactly what they are for.
- **`shuvarie open` was silently workspace-scoped.** It set `args.channel` and fell into the
  `--channel` path, so opening a channel by name from another directory reported "no channel in
  this workspace". The live check caught it: the error text named the wrong scope.

**The phase 2 checkpoint now holds**: two terminals, two workspaces, one daemon; `/detach` leaves a
turn running and `/open` finds it; a second terminal can watch and cannot type; `/kill-server`
leaves no process behind.

### Phase 3 — the server owns the database and the channel state

1. Drop `session_locks`; `in_use` from the host registry; delete the client-id lock API.
2. `import` / `export` / `run` become server requests instead of opening the store themselves
   (`src/cli.rs:188`'s `open_session_store` is deleted). `migrate` is the one command that still
   wants exclusive access and no server.
3. Quiescence (`channels { idle-minutes }`) and `server vacuum`; blob GC on server start.
4. Ask routing: offers to all controlling views, first answer wins; `approval` policy for unattended
   channels.

**Checkpoint**: exactly one process opens `data.db`. `crates/db` has no notion of a client id, a
heartbeat, or a sidecar file.

#### Landed

The checkpoint holds. `crates/db` no longer has any concept of a client, a heartbeat, or an
ownership table, and the only processes that open `data.db` are the daemon and `migrate` (which
refuses while the daemon is up, checking both the control plane and the lock so a daemon that is
still starting is caught too).

What went:

- **`channel_locks`, `LockAcquire`, `acquire/touch/release_channel_lock`, `locked_by_other`,
  `lock_row`, `takeover_channel_lock`, `locked_channel_ids`, `CHANNEL_LOCK_TTL_MS`,
  `CHANNEL_LOCK_HEARTBEAT_MS`, `Store::with_client_id`** — all of it, from `crates/db`, plus the
  core's heartbeat interval and its four acquire sites. The registry already refuses a second host
  for a channel, so within one daemon the lock was checking a fact that could not be false. The
  `lock_probe` binary and the multiprocess coordination test went with it: they existed to test the
  thing that no longer exists.
- **`in_use` from the database.** The field survives on `ChannelSummary` (the picker's chip is still
  meaningful) but the store always reports `false`; the daemon stamps it in the pump, where every
  `SessionsLoaded` the TUI renders passes through and the registry is already in hand. That is what
  lets `crates/db` forget that clients exist while the chip stays correct.
- **`import` and `export` opening the store.** Both are `Control` requests now, handled by the
  catalogue: the daemon reads the file and writes the store, and a channel named by handle is
  resolved against the catalogue (which reaches every workspace) rather than against a local store.

What arrived:

- **`channels { idle-minutes <n> }`** and quiescence. The sweep drops an unattended, idle host's
  agent; the channel row and its messages stay, so the next turn pays startup and nothing is lost.
  A host with a view attached or a turn streaming is never quiesced — the two cases where dropping
  the agent would interrupt something a person can see. Absent means never, which is right for a
  desktop; the daemon has no idle timeout of its own, because quiesced channels make it cheap.
- **`shuvarie server vacuum [--dry-run]`**, through the daemon. `vacuum_candidates` and `vacuum`
  express the same filter, so a preview always agrees with its action.

Tests: two new daemon integration tests (`export`/`import` round trip through the control plane;
`vacuum --dry-run` counting exactly what `vacuum` then deletes), a `channels { idle-minutes }`
config test, and the removal of the lock tests. Live check: `migrate` refusing under a daemon,
`export` writing through it, `vacuum --dry-run` reporting from the daemon's own store.

#### Ask routing, and the cleanup

**Ask routing landed.** `Control::PermissionDecide { channel, ask, decision }` carries an answer on
the control plane rather than as a `Command`, because the daemon is the only side that knows *which
view* answered — and the answer's routing rules are all about identity:

- **One answer settles the ask.** The core's pending-ask map is keyed by id and a second answer is a
  no-op, so the first controller to answer wins and a late one changes nothing. This needed no new
  code, which is worth saying: the property was already true and the test now pins it.
- **A watcher cannot answer.** Same rule as typing, enforced in two places so neither has to trust
  the other: the connection refuses a `PermissionDecide` from a view whose granted role is `Watch`,
  and `Host::send` refuses it again.
- **An unattended channel answers from its policy.** The pump sees every `PermissionRequested`, and
  when the channel's `ApprovalPolicy` is `Allow`/`Deny` *and* no controlling view is attached, it
  answers through the same command the core would have got from a client. A channel with only
  *watchers* still gets the policy's answer, because a watcher has nobody who may answer. `Ask`
  always waits — that is the interactive default, and the ask belongs to whoever is looking.

The policy is read from the store when the daemon starts hosting a channel, not when an ask
arrives: it decides who answers, so it has to be known before the first ask exists.

**The cleanup that preceded it.** Five loose ends and two renames, all in one pass:

- `Event::SessionLocked` and its TUI handler are gone. Nothing had emitted it since the lock table
  went, so it read as live behaviour while being dead code.
- Blob GC runs once at daemon start (a crash mid-purge could otherwise strand bytes no later cascade
  would revisit).
- `touch_channel` now moves the workspace's `last_used_at` as well as the channel's own timestamp,
  so "recent projects" means recent rather than "registered first".
- `ChannelView.position` is assigned (next in strip order) instead of sitting at zero forever.
- `migrate` → `gen-migration`, and `0001_channels_snapshot.toml` generated from the real schema via
  `gen-migration migration snapshot` rather than hand-written.
- `Tab` → `View` and `core::Session` → `Transcript`, done as hand-listed substitutions rather than a
  word-boundary sweep: `KeyCode::Tab` is the *keyboard key* (11 sites) and `AppMessage::Session` is
  a message variant that routes into `SessionScreen`. Both would have been silently broken by a
  `sed`, which is why the earlier phases deferred them.

`PROTOCOL_MIN`/`PROTOCOL_MAX` moved to `2` with `SessionLocked` gone: postcard's discriminants
shifted, and `1` was never released, so there is nothing to stay compatible with.

Tests: four policy unit tests (ask waits, allow/deny answer, a controller outranks the policy while
a watcher does not, other events untouched) and two daemon integration tests (an answer refused for
an unattached client and for a watcher, each with a distinguishable message; a channel keeps the
policy it was created under).

### Phase 4 — channels as a place, not a tab

1. Picker and welcome screen read the durable catalogue: recent projects, channels across
   workspaces, children under their root.
2. Durable view state: strip order, scroll, optional draft recovery, so `/open` after a crash lands
   where you were.
3. `@name` addressing and channel-to-channel messages; worker subagents promoted to real child
   channels (they already are rows — this makes them hosted and mentionable).

#### Landed

**The catalogue is the picker's source of truth.** `Store::catalogue_channels` returns every
channel — every workspace, children included — with the fields a picker draws (parent, kind,
approval, message count) in two queries rather than N+1: `COUNT(*) … GROUP BY channel_id` for the
counts, one pass over `channels` joined in memory against `workspaces`. `ChannelEntry` gained
`parent_id`, and `kind`/`approval` stopped being the placeholders `"root"`/`"ask"` they had been
since Phase 3 — they now come from the row, which is the difference between a catalogue and a
decoration.

The picker lists that catalogue: rows are ordered roots-newest-first with each root's children
directly beneath it, a child whose parent is not in the list promoted to a root, and a malformed
parent chain stopped by a visited set rather than a stack overflow. A *hosted* channel is
selectable — that is the watch path — and only delete refuses one. Search matches the title and
the handle, so `brisk` finds `@brisk-falcon`.

The welcome screen's closing page names the projects that already have channels, from
`WorkspaceEntry`. It draws nothing on a first run rather than an empty shelf.

**View state is durable, and the strip is the client's.** `Control::SetStrip` writes the whole
order (`channel_views.position`), because a partial write of an authoritative list is a
corruption waiting for a race; `Control::Strip` reads it back. The list is authoritative, so a
channel it omits loses its view row — and therefore its scroll. That is a deliberate split:
**a crash preserves, an explicit close discards.** Nothing sent a shorter list when the process
died, so `/open` after a crash lands where you were, which is the case the feature exists for.

Startup restores the strip: the loop reads the saved order and reattaches each channel (capped at
eight, so a crash that left twenty tabs does not start twenty agents before the first frame),
then re-sorts the strip into the saved order and returns focus to the channel the client itself
opened. `App::restoring` suppresses strip writes while that is in flight, because the first
restored tab would otherwise write a one-channel strip and delete the rest.

Scroll is restored on attach from the same view row, which closed a Phase-2 loose end: the attach
snapshot had carried `StoredScroll::default()` since the split, so the persisted scroll was
written and never read.

**`@name` addressing.** `Control::SendTo` delivers a message into another channel's agent; the
client resolves the handle from the catalogue (a handle matching two channels is an error, not a
guess) and the daemon hosts the target if nothing is. The receiving transcript is prefixed with
the sender's handle, because an instruction with no author reads as user intent. Only a client can
send one — no agent holds a control connection — so two channels cannot ping-pong unprompted,
which is what keeps this from being an agent loop. `/send @name text` is the surface, and `/open`
finally parses its argument (`takes_args` had never listed it).

Child channels are real: `CreateChannel.parent` is wired, a child inherits its parent's workspace
and may only *narrow* its approval policy (`Deny` or inherit — a worker spawning a worker must not
escalate its own gate), and `Catalogue::create_child` is the same path.

**Not landed, and deliberately:** `@`-completion in the composer. Addressing works (names resolve,
`/send` and `/open` accept them) but there is no popup listing channels as you type — that wants
the attach-finder's machinery generalised, which is its own change rather than a tail on this one.
Worker subagents are also still transient agents inside their manager's turn, not hosted child
channels: the row, the catalogue entry and the creation path exist, but promoting a worker to a
live channel means moving its conversation out of `WorkerSet` and into a host of its own.

### Phase 5 — hardening and docs

1. Version-skew UX in both directions; `shuvarie update` stopping the running server.
2. `env_fingerprint` drift warning; document that the daemon's environment governs provider keys and
   `run_shell`; `server.log` rotation and `shuvarie server logs`.
3. The `PeerCreds` check (already written in phase 0) turned on for release; socket and directory
   permission assertions in tests.
4. Docs: this file loses its "plan" framing; `README.md` gains "the daemon" and "channels";
   `AGENTS.md` gains the two new crates; `CHANGELOG.md` gains the upgrade path.
5. Only if profiling asks: batching beyond coalescing; attachment probes client-side.

#### Landed

**Version skew is a warning, never a refusal.** `crates/ipc/src/compat.rs` holds both comparisons,
beside the protocol range, because a client and a server that disagreed about what counts as skew
would each be confident and one of them wrong. `Skew::of` is symmetric — a client ahead of its
daemon and a daemon ahead of its client are the same situation — and the advice differs by direction:
restarting fixes an older daemon, and an *older client* is told to update instead (restarting would
change nothing). `Client` now keeps the `ServerInfo` its `Welcome` carried instead of discarding it,
so `skew()` is answerable anywhere a connection exists.

The TUI checks once at startup — the one moment the user is not mid-something — and shows the full
explanation in the warning popup plus a marker on the sidebar's version line, which *is* a version
fact and is where someone looks to ask "what am I running". `shuvarie server status` prints the same
warnings, because `status` is where someone looks *because* something felt stale. `shuvarie update`
stops the daemon before the binary swap, with `force`: a graceful wait could block on a human who has
walked away, and the caller has already decided the binary is being replaced.

**The environment fingerprint.** `env_fingerprint()` hashes `PATH`, `SHELL`, `HOME` and every key
variable the catalog names — the *values* hashed, never kept, so rotating a key counts as drift. That
last part is the design decision worth stating: presence-only would miss the common case, which is a
key that changed value since the daemon started. The daemon samples it once at startup (the
environment it inherited is the thing being described, so re-reading `std::env` later could only
describe its own mutations) and reports it in `ServerInfo`. An empty fingerprint from an older daemon
is read as "no opinion", not as drift: absence is not a difference, and warning about it would put a
permanent complaint in front of someone with nothing to fix.

The warning names the two features that read the daemon's environment — provider keys and `run_shell`
— because a user who does not know that will debug the wrong process. It is documented in `README.md`
under "The daemon".

**Log rotation and `shuvarie server logs`.** `paths::rotate_log` moves a log past 4 MiB to
`server.log.1`, called from `spawn_detached` before the file is opened for append — the only moment
nothing holds it, and one rotation per daemon start is the right frequency. One generation, replaced
rather than numbered, so a long-lived install cannot fill the data dir. A failed rotation is reported
and ignored: losing a generation of log is not a reason to refuse to start.

`server logs [-n N] [-f] [--previous] [--path]` reads it. `--follow` polls rather than watching, since
this is a human watching a log and one loop is portable without a second file-watching dependency;
a file that shrinks is re-read from the start, so a daemon restart does not leave the follow silently
past the end.

**The `PeerCreds` check and the permission assertions.** The check was already wired into the accept
path (`lifecycle.rs`); what was missing was the tests. `a_connection_from_this_user_passes_the_peer_
check` pins the *accepting* half — a false negative here would refuse every client on a platform whose
credentials look different from ours — and `ensure_private_dir` gained tests for a directory created
`0700` and for a pre-existing `0755` one being tightened. The socket's `0600` and the lock file's were
already asserted; that is now the complete set: directory, socket, lock.

Writing those assertions found a real hole. The **runtime** directory was `0700` and the socket
`0600` — the pair this document had been calling "the security boundary" — but the **data**
directory was created with a bare `create_dir_all` under the usual `0022` umask, so it was `0755`,
holding `data.db` (every prompt, every tool output, every transcript in the install) and a
`0644` `server.log`. On a shared machine any local user could read all of it. The socket was the
front door and it was locked; the room behind it was not. Both directories now go through
`ensure_private_dir`, the log is created `0600` by `paths::open_log`, and
`the_daemon_creates_private_directories` asserts the modes on a live daemon so the next
`create_dir_all` cannot quietly reintroduce it. The database files stay `0644`: they are inside a
`0700` directory, which is the intended pattern, and the test says so.

**Docs.** This file lost its plan framing (above); `README.md` gained "The daemon" and "Channels";
`AGENTS.md` gained both crates in phase 4; `CHANGELOG.md` gained a hand-written "Upgrade notes"
section, deliberately outside the generated release sections — git-cliff writes the release bodies
from commits, and an upgrade path is the one thing a commit log cannot say.

**Not done, and why.** Item 5 (batching beyond coalescing, attachment probes client-side) was
conditional on profiling asking, and it has not: the pump's coalescing has not shown up in any
measurement taken while landing these phases. The two are noted as available rather than outstanding.

## Risks

| Risk | Why it bites | Mitigation |
| --- | --- | --- |
| The channel rename is a wide diff that hides behaviour changes | `Session` means three things today | one mechanical commit with no behaviour change, reviewed alone; user-facing strings in phase 2 |
| `/detach` surprises people who expected the agent to stop | it is the semantic heart of the change | name it in the changelog, keep the busy marker on the strip, offer `--stop` on the command |
| Serde on `Event` rots | every new variant must stay wire-clean | the per-variant round-trip test plus the golden-packet test |
| A stale or wedged daemon bricks the CLI | the socket exists, nobody listens | the lock file is the authority; bounded connect retry; `server start` never errors |
| Env drift after auto-start | `/scan-providers` and `run_shell` see the daemon's environment | `env_fingerprint` + status-row warning + `server restart` in the message |
| Token deltas saturate the socket | one frame per SSE delta, per channel | coalescing in the writer task from day one |
| Migration loses history | `u64` message ids are per-DB | reuse the importer's remap, `--dry-run`, sources never mutated, `--prune` renames |
| A channel row and its host disagree | durable state vs live state, across crashes | `last_active_at` + `generation`; a host is always derived from the row, never the reverse |
| A wedged channel wedges the daemon | one task per channel in one process | per-channel tasks and channels (already the shape), cancel-on-disconnect, quiescence, `Status` reporting busy channels |
| Windows parity | named pipes are a second code path | one transport module behind `Acceptor`/`Connection`; CI must run the ipc tests on Windows |
| Test isolation | tests would touch the real `data.db` and real socket | phase 0's directory overrides, before anything else lands |
| A wire change silently desyncs an old daemon | postcard cannot skip an unknown field, so a mismatch is a decode error, not a frame to ignore | `PROTOCOL_MAX` discipline, the postcard layout fixture, and `update` stopping the server |
| `ipc-channel` pins `uuid < 1.27.0` | the workspace also depends on `uuid` (v7 ids) | keep the workspace `uuid` under that bound and check it on every bump |
| Blocking `!Sync` receivers | they cannot live in the tokio select loop | one dedicated `spawn_blocking` reader thread per client, with an explicit stop path |
| Many views on one channel | fan-out is one serialization and one write per view, so a stalled view would stall the rest | per-view bounded queue and writer; a view that stays full is detached |
| Two crates, two codecs, three platforms | more surface than one hand-rolled byte stream | `crates/ipc` owns all of it, and CI must run the attach handshake on Windows and macOS, not only Linux |
| `interprocess` carries an anti-LLM dependency policy | its author removes upstream dependencies that fail it, which can churn our graph | pin the version, review on upgrade, and keep it behind `crates/ipc` so a swap stays local |
| A faster transport is proposed again (`shmipc`, io_uring, shared arenas) | the temptation is to swap the transport before knowing where the time goes | the transport sits behind `crates/ipc`; phase 0 records the benchmark gate above, so a swap needs a profile, not an argument |

## Open questions

1. **Does the strip follow the client or the install?** Proposal: per install (`client-id` in the
   data dir), so a second terminal restores the strip — but two concurrent TUIs then share scroll
   ("last writer wins", as today). The alternative is per-process identity and a strip that resets.
2. **Can two clients control one channel?** Proposal: no — one controller, N watchers, refused with
   the existing `SessionLocked` shape. Shared control is a much larger change to `App`'s assumption
   that it owns the transcript.
3. **What happens to a channel whose workspace directory vanished?** Proposal: it stays in the
   catalogue, marked unavailable, and creating a turn fails with that reason. `migrate --prune` /
   `server vacuum` are the only things that delete.
4. **Should `run` (headless) use the server?** It must, or two writers exist — but a `run` that has
   to start a daemon on a CI box is heavy. Proposal: use the server when one is running, otherwise
   run in-process holding the exclusive DB lock. One rule, "one writer", two enforcements.
5. **Do child channels get their own approval policy, or inherit?** Proposal: inherit at creation,
   overridable — a worker spawning a worker must not escalate its own gate.
6. **Does quiescence ever drop a channel with a pending ask?** Proposal: no; a pending ask pins the
   host, because the ask is the only thing the user might be coming back for.
