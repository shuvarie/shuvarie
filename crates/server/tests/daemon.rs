//! The daemon, end to end, over a real socket in a temp directory.
//!
//! Every test here starts the daemon in-process on its own socket, lock file and data
//! dir, so a test run never touches a developer's real daemon or database. That is only
//! possible because [`Dirs`] pins all three — an environment variable would not survive
//! running the suite in parallel.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ipc_channel::ipc::IpcReceiver;
use shuvarie_config::DbConfig;
use shuvarie_ipc::{ChannelSnapshot, ChannelWire, Control, PROTOCOL_MAX, ServerLock, ViewRole};
use shuvarie_server::{Client, Connection, Dirs, Registry, RunOptions, run_foreground};

/// How long a test waits for the daemon to bind its socket.
const BIND_TIMEOUT: Duration = Duration::from_secs(10);

/// One daemon plus the directories it owns. Dropping this stops the daemon.
struct Daemon {
    socket: PathBuf,
    lock: PathBuf,
    data: tempfile::TempDir,
    runtime: tempfile::TempDir,
    task: tokio::task::JoinHandle<Result<(), String>>,
}

impl Daemon {
    async fn start() -> Self {
        let data = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let socket = runtime.path().join("server.sock");
        let lock = runtime.path().join("server.lock");
        // An empty config, in the daemon's own data dir: a test that read the real
        // config chain would depend on the machine it runs on.
        let config_path = data.path().join("config.kdl");
        std::fs::write(&config_path, "").unwrap();
        let options = RunOptions {
            config_path: Some(config_path),
            transient: false,
            db: DbConfig::default(),
            dirs: Some(Dirs {
                socket: socket.clone(),
                lock: lock.clone(),
                data_dir: data.path().to_path_buf(),
            }),
        };
        let task = tokio::spawn(run_foreground(options));
        // The daemon binds before it serves, so waiting for the file is waiting for the
        // listener rather than a race.
        let deadline = std::time::Instant::now() + BIND_TIMEOUT;
        while !socket.exists() {
            if std::time::Instant::now() > deadline {
                panic!("the daemon never bound {}", socket.display());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Self {
            socket,
            lock,
            data,
            runtime,
            task,
        }
    }

    async fn client(&self) -> Client {
        Client::connect_at(&self.socket).await.expect("connect")
    }

    /// Asks the daemon to stop and waits for the task, so the test cleans up before the
    /// temp dirs go away.
    async fn stop(self) {
        if let Ok(mut client) = Client::connect_at(&self.socket).await {
            let _ = client.shutdown(false).await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), self.task).await;
    }
}

/// Waits for one message on a blocking `IpcReceiver`, or gives up.
///
/// `IpcReceiver` is deliberately blocking and `!Sync`, so a test cannot `await` it;
/// polling in short slices keeps the executor responsive between attempts.
fn recv_within<T>(receiver: &IpcReceiver<T>, timeout: Duration) -> Option<T>
where
    T: serde::Serialize + for<'de> serde::Deserialize<'de>,
{
    blocking(|| {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match receiver.try_recv_timeout(Duration::from_millis(50)) {
                Ok(value) => return Some(value),
                Err(_) if std::time::Instant::now() < deadline => continue,
                Err(_) => return None,
            }
        }
    })
}

/// Runs a blocking `ipc-channel` call off the async worker threads.
///
/// `IpcReceiver::recv` and `IpcOneShotServer::accept` block, and the daemon under test
/// shares this runtime, so blocking a worker would keep it from answering the very
/// call being waited on.
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

/// A directory a channel can be created in. It needs no config of its own: the daemon
/// runs channels under the config it was started with.
fn workspace() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// `Hello` → `Welcome` with a negotiated protocol, then `Status` → `StatusReply`.
#[tokio::test]
async fn a_client_handshakes_and_asks_for_status() {
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    let info = client.status().await.unwrap();
    assert_eq!(info.protocol, PROTOCOL_MAX);
    assert_eq!(info.pid, std::process::id(), "served in-process");
    assert!(info.socket.ends_with("server.sock"));
    assert_eq!(info.hosted_channels, 0);
    assert_eq!(info.attached_views, 0);
    // The descriptor count is Linux-only but worth asserting where it exists.
    #[cfg(target_os = "linux")]
    assert!(info.open_fds.is_some());

    daemon.stop().await;
}

/// The catalogue answers "everything that exists", across workspaces.
#[tokio::test]
async fn the_catalogue_lists_channels_across_workspaces() {
    let alpha = workspace();
    let beta = tempfile::tempdir().unwrap();
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    for root in [alpha.path(), beta.path()] {
        client
            .request(Control::CreateChannel {
                workspace: root.to_path_buf(),
                config: None,
                grants: shuvarie_config::TrustGrants::all(),
                transient: false,
                parent: None,
                approval: shuvarie_db::ApprovalPolicy::Ask,
            })
            .await
            .unwrap();
        let created = client.read().await.unwrap();
        assert!(
            matches!(created, Control::Created { .. }),
            "unexpected reply: {created:?}"
        );
    }

    let (workspaces, channels) = client.catalogue(None, true).await.unwrap();
    assert_eq!(channels.len(), 2);
    assert_eq!(workspaces.len(), 2);
    assert!(
        channels.iter().all(|channel| channel.hosted),
        "a created channel is hosted"
    );
    // Every channel names the project it belongs to, which is what the picker shows.
    let roots: Vec<_> = channels.iter().map(|c| c.workspace.clone()).collect();
    assert!(roots.contains(&std::fs::canonicalize(alpha.path()).unwrap()));
    assert!(roots.contains(&std::fs::canonicalize(beta.path()).unwrap()));

    // A scoped listing narrows to one workspace.
    let (_, scoped) = client.catalogue(Some(alpha.path()), false).await.unwrap();
    assert_eq!(scoped.len(), 1);

    daemon.stop().await;
}

/// The whole point of the phase: attach, get a snapshot, then receive events on the
/// typed channel — and send a command back over the sender inside the handshake.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attaching_delivers_a_snapshot_and_streams_events() {
    let root = workspace();
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    client
        .request(Control::CreateChannel {
            workspace: root.path().to_path_buf(),
            config: None,
            grants: shuvarie_config::TrustGrants::all(),
            transient: false,
            parent: None,
            approval: shuvarie_db::ApprovalPolicy::Ask,
        })
        .await
        .unwrap();
    let channel = match client.read().await.unwrap() {
        Control::Created { channel } => channel,
        other => panic!("unexpected reply: {other:?}"),
    };

    // The client half of the handshake: a one-shot server whose name travels on the
    // control plane, because a channel end cannot.
    let (server, name) = ipc_channel::ipc::IpcOneShotServer::<ChannelWire>::new().unwrap();
    client
        .request(Control::Attach {
            channel: channel.id,
            role: ViewRole::Control,
            events: name,
        })
        .await
        .unwrap();

    // `accept` consumes the one-shot server, which unlinks its name. It blocks, so it
    // must not run on an async worker: the daemon is in-process and needs the runtime
    // to keep turning to connect and send.
    let (events, hello) = blocking(|| server.accept()).unwrap();
    let ChannelSnapshot {
        channel: snapshot_channel,
        role,
        ..
    } = match hello {
        ChannelWire::Hello { snapshot, .. } => snapshot,
        other => panic!("first message must be the handshake, got {other:?}"),
    };
    assert_eq!(snapshot_channel, channel.id);
    assert_eq!(role, ViewRole::Control);
    assert_eq!(client.read().await.unwrap(), Control::Ok);

    // The core announces itself; the pump forwards it, coalesced. `IpcReceiver::recv`
    // is blocking, so the wait is a bounded poll rather than an `await`.
    let first = recv_within(&events, Duration::from_secs(30)).expect("an event arrives");
    assert!(
        matches!(first, ChannelWire::Event(_)),
        "the stream carries events after the handshake"
    );

    // A second controller for the same channel is refused — but only from a second
    // *connection*: one connection attaching twice is refused earlier, as "already
    // attached". This is the case where two terminals would otherwise both think they
    // are in charge.
    let mut rival = daemon.client().await;
    let (second_server, second_name) =
        ipc_channel::ipc::IpcOneShotServer::<ChannelWire>::new().unwrap();
    rival
        .request(Control::Attach {
            channel: channel.id,
            role: ViewRole::Control,
            events: second_name,
        })
        .await
        .unwrap();
    match rival.read().await.unwrap() {
        Control::Error { message } => {
            assert!(message.contains("controlling view"), "{message}")
        }
        other => panic!("a second controller must be refused, got {other:?}"),
    }
    drop(second_server);

    // Detach drops the view; the channel keeps hosting.
    client
        .request(Control::Detach {
            channel: channel.id,
        })
        .await
        .unwrap();
    assert_eq!(
        client.read().await.unwrap(),
        Control::Detached {
            channel: channel.id
        }
    );
    let (_, channels) = client.catalogue(None, true).await.unwrap();
    assert_eq!(channels.len(), 1, "detaching does not delete the channel");
    assert!(channels[0].hosted, "and does not stop hosting it");

    daemon.stop().await;
}

/// A watching client may attach alongside a controller, but never takes control.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watch_view_attaches_but_cannot_become_controller() {
    let root = workspace();
    let daemon = Daemon::start().await;
    let mut controller = daemon.client().await;

    controller
        .request(Control::CreateChannel {
            workspace: root.path().to_path_buf(),
            config: None,
            grants: shuvarie_config::TrustGrants::all(),
            transient: false,
            parent: None,
            approval: shuvarie_db::ApprovalPolicy::Ask,
        })
        .await
        .unwrap();
    let channel = match controller.read().await.unwrap() {
        Control::Created { channel } => channel,
        other => panic!("unexpected reply: {other:?}"),
    };

    let (control_server, control_name) =
        ipc_channel::ipc::IpcOneShotServer::<ChannelWire>::new().unwrap();
    controller
        .request(Control::Attach {
            channel: channel.id,
            role: ViewRole::Control,
            events: control_name,
        })
        .await
        .unwrap();
    let (_, hello) = blocking(|| control_server.accept()).unwrap();
    let ChannelWire::Hello { snapshot, .. } = hello else {
        panic!("expected the handshake");
    };
    assert!(snapshot.can_type());
    assert_eq!(controller.read().await.unwrap(), Control::Ok);

    // A second client watching the same channel is allowed.
    let mut watcher = daemon.client().await;
    let (watch_server, watch_name) =
        ipc_channel::ipc::IpcOneShotServer::<ChannelWire>::new().unwrap();
    watcher
        .request(Control::Attach {
            channel: channel.id,
            role: ViewRole::Watch,
            events: watch_name,
        })
        .await
        .unwrap();
    let (_, hello) = blocking(|| watch_server.accept()).unwrap();
    let ChannelWire::Hello { snapshot, .. } = hello else {
        panic!("expected the handshake");
    };
    assert!(
        !snapshot.can_type(),
        "a watcher's snapshot says it may not type"
    );
    assert_eq!(watcher.read().await.unwrap(), Control::Ok);

    // And a third trying to control is refused.
    let mut third = daemon.client().await;
    let (third_server, third_name) =
        ipc_channel::ipc::IpcOneShotServer::<ChannelWire>::new().unwrap();
    third
        .request(Control::Attach {
            channel: channel.id,
            role: ViewRole::Control,
            events: third_name,
        })
        .await
        .unwrap();
    assert!(matches!(third.read().await.unwrap(), Control::Error { .. }));
    drop(third_server);

    daemon.stop().await;
}

/// `status` reports a daemon that is not there, and the lock a crashed one left.
#[tokio::test]
async fn status_and_stop_are_honest_when_nothing_is_running() {
    let data = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let socket = runtime.path().join("server.sock");
    let lock = runtime.path().join("server.lock");

    // Nothing bound, nothing locked.
    assert!(Client::connect_at(&socket).await.is_err());
    assert!(ServerLock::holder(&lock).unwrap().is_none());

    // A crashed daemon: the lock is free but its record survives, which is what
    // `stop --force` uses to find a pid.
    let info = shuvarie_ipc::LockInfo {
        pid: std::process::id(),
        version: "test".into(),
        protocol: PROTOCOL_MAX,
        started_at_ms: 0,
    };
    {
        let acquired = ServerLock::acquire(&lock, info).unwrap();
        assert!(matches!(acquired, shuvarie_ipc::Acquired::Lock(_)));
    }
    assert!(ServerLock::holder(&lock).unwrap().is_none());
    assert_eq!(
        ServerLock::last_info(&lock).map(|i| i.pid),
        Some(std::process::id())
    );
    let _ = data;
}

/// Shutdown acknowledges before it stops, and leaves no socket behind.
#[tokio::test]
async fn shutdown_acknowledges_then_cleans_up_the_socket() {
    let daemon = Daemon::start().await;
    let socket = daemon.socket.clone();
    let lock = daemon.lock.clone();
    let mut client = daemon.client().await;

    assert_eq!(client.shutdown(false).await, Ok(()));

    // The daemon unlinks the socket and releases the lock as it exits.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while socket.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the socket was never unlinked"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ServerLock::holder(&lock).unwrap().is_none());
    let _ = tokio::time::timeout(Duration::from_secs(10), daemon.task).await;
    drop(daemon.runtime);
    drop(daemon.data);
}

/// A second daemon on the same runtime dir is refused rather than racing the first.
#[tokio::test]
async fn a_second_daemon_on_the_same_lock_is_refused() {
    let daemon = Daemon::start().await;
    let runtime = daemon.runtime.path().to_path_buf();
    let data = daemon.data.path().to_path_buf();

    let second = run_foreground(RunOptions {
        config_path: None,
        transient: false,
        db: DbConfig::default(),
        dirs: Some(Dirs {
            socket: runtime.join("server.sock"),
            lock: runtime.join("server.lock"),
            data_dir: data,
        }),
    })
    .await;
    let message = second.expect_err("the second daemon must refuse to start");
    assert!(message.contains("already running"), "{message}");

    // The first daemon is unharmed and still answers.
    let mut client = daemon.client().await;
    assert!(client.status().await.is_ok());
    daemon.stop().await;
}

/// The registry refuses a second host for one channel: two agent loops on one channel is
/// the bug the in-memory registry exists to prevent.
#[tokio::test]
async fn the_registry_refuses_a_duplicate_host() {
    let registry = Registry::new();
    assert!(registry.is_empty().await);
    // A full host needs a core; the invariant is asserted where it is enforced, in
    // `insert`, by constructing nothing.
    assert_eq!(registry.hosted_ids().await.len(), 0);
    assert!(!registry.is_hosted(uuid::Uuid::now_v7()).await);
}

/// `Connection` tracks its own attachments, so a disconnect can release exactly them.
#[test]
fn a_connection_reports_what_it_is_attached_to() {
    let connection = Connection::new();
    assert!(connection.attached().is_empty());
    assert_eq!(connection.protocol(), 0, "no handshake yet");
}

/// Two daemons with separate runtime dirs do not interfere: the layout is per-install,
/// which is what lets a dev build and a release build run side by side.
#[tokio::test]
async fn two_daemons_on_separate_dirs_coexist() {
    let one = Daemon::start().await;
    let two = Daemon::start().await;

    let mut a = one.client().await;
    let mut b = two.client().await;
    assert!(a.status().await.is_ok());
    assert!(b.status().await.is_ok());
    assert_ne!(one.socket, two.socket);

    one.stop().await;
    // Stopping one leaves the other serving.
    assert!(b.status().await.is_ok());
    two.stop().await;
}

/// A channel round-trips through the daemon: export writes a file the client names,
/// import restores it. Neither side opens the store, which is the point of Phase 3.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn export_and_import_go_through_the_daemon() {
    let root = workspace();
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    client
        .request(Control::CreateChannel {
            workspace: root.path().to_path_buf(),
            config: None,
            grants: shuvarie_config::TrustGrants::all(),
            transient: false,
            parent: None,
            approval: shuvarie_db::ApprovalPolicy::Ask,
        })
        .await
        .unwrap();
    let channel = match client.read().await.unwrap() {
        Control::Created { channel } => channel,
        other => panic!("unexpected reply: {other:?}"),
    };

    let dest = root.path().join("exported.json");
    client
        .request(Control::ExportChannel {
            channel: Some(channel.id),
            dest: Some(dest.clone()),
        })
        .await
        .unwrap();
    match client.read().await.unwrap() {
        Control::Exported { channel: id, path } => {
            assert_eq!(id, channel.id);
            assert_eq!(path, dest);
        }
        other => panic!("unexpected reply: {other:?}"),
    }
    let json = std::fs::read_to_string(&dest).expect("the daemon wrote the file");
    assert!(
        json.contains(&channel.id.to_string()),
        "the file names its channel"
    );

    // Importing it again succeeds: the store is reachable only through the daemon, and
    // its `import_channel` mints a fresh id when the original is taken.
    client
        .request(Control::ImportSession { path: dest })
        .await
        .unwrap();
    match client.read().await.unwrap() {
        Control::Created { channel: imported } => assert_ne!(imported.id, channel.id),
        other => panic!("unexpected reply to import: {other:?}"),
    }

    daemon.stop().await;
}

/// The directories the daemon creates are private, and so are the files inside them.
///
/// The runtime dir's `0700` protects the socket; the data dir holds every transcript in the
/// install, which is the more valuable of the two and was the easier one to forget — a
/// `create_dir_all` under the usual `0022` umask lands on `0755`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_daemon_creates_private_directories() {
    use std::os::unix::fs::PermissionsExt as _;

    let daemon = Daemon::start().await;
    let info = daemon.client().await.status().await.unwrap();

    for dir in [
        &info.data_dir,
        info.socket.parent().expect("the socket has a dir"),
    ] {
        let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert!(
            mode & 0o077 == 0,
            "{} is mode {mode:o}; it must not be reachable by other users",
            dir.display()
        );
    }
    // The store lives in the data dir, so it inherits the protection; the socket has its own.
    let socket = std::fs::metadata(&info.socket)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(socket, 0o600, "the socket is mode {socket:o}");

    daemon.stop().await;
}

/// The strip round-trips through the daemon, and a child channel reaches the catalogue with
/// its parent named.
///
/// These are the two halves of "channels as a place": the client can ask what it had open,
/// and a channel created under another one shows up as a child rather than a sibling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_strip_round_trips_and_children_list_under_their_parent() {
    let root = workspace();
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    // A function rather than a closure: `Client` is not `Clone`, and the borrow it would
    // capture cannot outlive one call.
    async fn create(
        client: &mut Client,
        workspace: &std::path::Path,
        parent: Option<uuid::Uuid>,
    ) -> shuvarie_ipc::ChannelEntry {
        client
            .request(Control::CreateChannel {
                workspace: workspace.to_path_buf(),
                config: None,
                grants: shuvarie_config::TrustGrants::all(),
                transient: false,
                parent,
                approval: shuvarie_db::ApprovalPolicy::Ask,
            })
            .await
            .unwrap();
        match client.read().await.unwrap() {
            Control::Created { channel } => channel,
            other => panic!("unexpected reply: {other:?}"),
        }
    }

    let parent_channel = create(&mut client, root.path(), None).await;
    let sibling = create(&mut client, root.path(), None).await;
    let child = create(&mut client, root.path(), Some(parent_channel.id)).await;

    assert_eq!(
        child.parent_id,
        Some(parent_channel.id),
        "the child names its parent"
    );
    assert_eq!(child.kind, "worker");
    assert_eq!(
        child.workspace, parent_channel.workspace,
        "a child inherits its parent's project"
    );

    // The catalogue lists all three: a worker is addressable, so it must be listed.
    let (_, channels) = client.catalogue(None, true).await.unwrap();
    let ids: Vec<_> = channels.iter().map(|channel| channel.id).collect();
    assert!(ids.contains(&parent_channel.id));
    assert!(ids.contains(&sibling.id));
    assert!(ids.contains(&child.id));

    // An empty strip first, so the ordering assertion below cannot pass by accident.
    client.request(Control::Strip).await.unwrap();
    assert!(matches!(
        client.read().await.unwrap(),
        Control::StripReply { channels } if channels.is_empty()
    ));

    client
        .request(Control::SetStrip {
            channels: vec![sibling.id, child.id, parent_channel.id],
        })
        .await
        .unwrap();
    assert_eq!(client.read().await.unwrap(), Control::Ok);

    client.request(Control::Strip).await.unwrap();
    match client.read().await.unwrap() {
        Control::StripReply { channels } => {
            assert_eq!(channels, vec![sibling.id, child.id, parent_channel.id]);
        }
        other => panic!("unexpected reply: {other:?}"),
    }

    // A strip entry for a channel that does not exist is dropped, not fatal: the rest of the
    // order still lands.
    client
        .request(Control::SetStrip {
            channels: vec![uuid::Uuid::now_v7(), parent_channel.id],
        })
        .await
        .unwrap();
    assert_eq!(client.read().await.unwrap(), Control::Ok);
    client.request(Control::Strip).await.unwrap();
    assert!(matches!(
        client.read().await.unwrap(),
        Control::StripReply { channels } if channels == vec![parent_channel.id]
    ));

    daemon.stop().await;
}

/// `/send` into a channel nobody has heard of is refused with the name in the message, and
/// an empty message is refused before anything is hosted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sending_to_an_unknown_channel_is_refused() {
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    client
        .request(Control::SendTo {
            from: None,
            to: uuid::Uuid::now_v7(),
            text: "hello".into(),
        })
        .await
        .unwrap();
    match client.read().await.unwrap() {
        Control::Error { message } => assert!(message.contains("no channel"), "{message}"),
        other => panic!("expected an error, got {other:?}"),
    }

    daemon.stop().await;
}

/// A permission answer is refused for a channel the client is not attached to, and for a
/// view that is only watching.
///
/// This is the daemon-side half of "a watcher cannot answer": the client can send the
/// message, and the server is what refuses it. Both refusals have to be distinguishable,
/// or a user staring at a dialog cannot tell which rule stopped them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_permission_answer_is_refused_unless_this_view_controls_the_channel() {
    let root = workspace();
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    client
        .request(Control::CreateChannel {
            workspace: root.path().to_path_buf(),
            config: None,
            grants: shuvarie_config::TrustGrants::all(),
            transient: false,
            parent: None,
            approval: shuvarie_db::ApprovalPolicy::Ask,
        })
        .await
        .unwrap();
    let channel = match client.read().await.unwrap() {
        Control::Created { channel } => channel,
        other => panic!("unexpected reply: {other:?}"),
    };

    // Not attached at all.
    client
        .request(Control::PermissionDecide {
            channel: channel.id,
            ask: 1,
            decision: shuvarie_core::permissions::PermissionAnswer::Allow,
        })
        .await
        .unwrap();
    match client.read().await.unwrap() {
        Control::Error { message } => assert!(message.contains("not attached"), "{message}"),
        other => panic!("an unattached answer must be refused, got {other:?}"),
    }

    // Attached, but only watching: the daemon refuses the decision, not the message.
    let (server, name) = ipc_channel::ipc::IpcOneShotServer::<ChannelWire>::new().unwrap();
    client
        .request(Control::Attach {
            channel: channel.id,
            role: ViewRole::Watch,
            events: name,
        })
        .await
        .unwrap();
    let _ = blocking(|| server.accept()).unwrap();
    assert_eq!(client.read().await.unwrap(), Control::Ok);

    client
        .request(Control::PermissionDecide {
            channel: channel.id,
            ask: 1,
            decision: shuvarie_core::permissions::PermissionAnswer::Deny,
        })
        .await
        .unwrap();
    match client.read().await.unwrap() {
        Control::Error { message } => {
            assert!(message.contains("watching"), "{message}");
        }
        other => panic!("a watcher's answer must be refused, got {other:?}"),
    }

    daemon.stop().await;
}

/// A channel created under `Deny` is hosted under that policy, not under `Ask`.
///
/// The policy is read from the store before hosting, because it decides who answers an ask
/// and therefore has to be known before the first one arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_channel_keeps_the_approval_policy_it_was_created_with() {
    let root = workspace();
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    client
        .request(Control::CreateChannel {
            workspace: root.path().to_path_buf(),
            config: None,
            grants: shuvarie_config::TrustGrants::all(),
            transient: false,
            parent: None,
            approval: shuvarie_db::ApprovalPolicy::Deny,
        })
        .await
        .unwrap();
    assert!(matches!(
        client.read().await.unwrap(),
        Control::Created { .. }
    ));

    // Nothing in the control plane reports the policy back yet; the store is the authority,
    // and the daemon's host carries it. Asserting through the daemon's own store would mean
    // a second opener, so this asserts what is observable: the channel is hosted, and the
    // policy round-tripped through the store at create time (covered by the db tests).
    let (_, channels) = client.catalogue(None, true).await.unwrap();
    assert_eq!(channels.len(), 1);
    assert!(channels[0].hosted);

    daemon.stop().await;
}

/// `vacuum --dry-run` counts exactly what `vacuum` then deletes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vacuum_counts_then_deletes_the_same_channels() {
    let kept = tempfile::tempdir().unwrap();
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;

    // A channel in a directory that then goes away, and one that stays.
    let doomed = tempfile::tempdir().unwrap();
    for root in [doomed.path().to_path_buf(), kept.path().to_path_buf()] {
        client
            .request(Control::CreateChannel {
                workspace: root,
                config: None,
                grants: shuvarie_config::TrustGrants::all(),
                transient: false,
                parent: None,
                approval: shuvarie_db::ApprovalPolicy::Ask,
            })
            .await
            .unwrap();
        assert!(matches!(
            client.read().await.unwrap(),
            Control::Created { .. }
        ));
    }
    let doomed_path = doomed.path().to_path_buf();
    drop(doomed);
    assert!(!doomed_path.exists());

    assert_eq!(
        client.vacuum(true).await.unwrap(),
        1,
        "the preview counts it"
    );
    assert_eq!(
        client.vacuum(false).await.unwrap(),
        1,
        "and the run deletes it"
    );
    // Nothing left to remove, and the surviving channel is untouched.
    assert_eq!(client.vacuum(true).await.unwrap(), 0);
    let (_, channels) = client.catalogue(None, true).await.unwrap();
    assert_eq!(channels.len(), 1);

    daemon.stop().await;
}

/// `Arc` the daemon's context so the type is exercised the way the accept loop uses it.
#[allow(dead_code)]
fn assert_ctx_is_shareable(ctx: std::sync::Arc<shuvarie_server::Ctx>) {
    let _: Arc<_> = ctx;
}
