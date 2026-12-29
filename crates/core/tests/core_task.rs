use std::path::PathBuf;

use shuvarie_core::{
    Active, Command, Config, Connections, Event, ProviderConfig, Session, StartupSession,
    TitleConfig, TrustGrants, run,
};
use shuvarie_db::Store;

fn empty_config() -> Config {
    isolate_state();
    let mut config = Config::default();
    // A compaction spills the conversation it replaces, and a test must not write
    // into the real data directory: each config gets its own scratch root.
    config.context.transcript_dir = Some(
        std::env::temp_dir()
            .join(format!(
                "shuvarie-transcripts-{}-{}",
                std::process::id(),
                NEXT_SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ))
            .to_string_lossy()
            .into_owned(),
    );
    config
}

/// Distinguishes one test's scratch transcript root from another's: a shared
/// root would let two compactions in parallel see each other's spills.
static NEXT_SCRATCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn empty_connections() -> Connections {
    Connections::default()
}

/// A connection whose endpoint refuses connections: the stream fails with a
/// retryable `Connection failed`, so the busy state (and the retry wait) is
/// deterministic on any machine.
fn dead_endpoint_connections() -> Connections {
    let mut connections = empty_connections();
    connections.providers.insert(
        "dead".into(),
        ProviderConfig::new(
            "dead",
            "ollama",
            None,
            Some("http://127.0.0.1:9".to_string()),
        ),
    );
    connections.active = Some(Active {
        provider: "dead".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    connections
}

fn temp_connections_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "shuvarie-test-{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    dir.join("shuvarie").join("connections.kdl")
}

fn temp_config_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "shuvarie-test-{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    dir.join("shuvarie").join("config.kdl")
}

async fn recv_skills_loaded(
    event_rx: &mut tokio::sync::mpsc::Receiver<Event>,
) -> Vec<shuvarie_core::McpStatus> {
    let ev = event_rx.recv().await.expect("event");
    assert!(
        matches!(ev, Event::SkillsLoaded { .. }),
        "expected SkillsLoaded as the first startup event, got {ev:?}"
    );
    let ev = event_rx.recv().await.expect("event");
    assert!(
        matches!(ev, Event::CustomCommandsLoaded { .. }),
        "expected CustomCommandsLoaded as the second startup event, got {ev:?}"
    );
    let ev = event_rx.recv().await.expect("event");
    assert!(
        matches!(ev, Event::ScenesLoaded { .. }),
        "expected ScenesLoaded as the third startup event, got {ev:?}"
    );
    let ev = event_rx.recv().await.expect("event");
    match ev {
        Event::McpStatus { servers } => servers,
        other => panic!("expected McpStatus as the fourth startup event, got {other:?}"),
    }
}

/// A title the built-in generator could have produced: an adjective and a
/// noun from its word lists, fitting the default `max-chars` cap.
fn assert_builtin_title(title: &str) {
    let (adjective, noun) = title
        .split_once(' ')
        .unwrap_or_else(|| panic!("not an adjective/noun title: {title:?}"));
    assert!(
        shuvarie_core::title::BUILTIN_ADJECTIVES.contains(&adjective),
        "unexpected adjective in {title:?}"
    );
    assert!(
        shuvarie_core::title::BUILTIN_NOUNS.contains(&noun),
        "unexpected noun in {title:?}"
    );
    assert!(
        title.chars().count() <= TitleConfig::default().max_chars,
        "title exceeds max-chars: {title:?}"
    );
}

#[tokio::test]
async fn scenes_loaded_carries_conflict_warnings() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let scene_set = shuvarie_core::SceneSet {
        scenes: Default::default(),
        warnings: vec![
            "scene `Plan` is defined multiple times in the local config \
             (shuvarie.kdl, scene.d/plan.kdl); loading none of them"
                .to_string(),
        ],
    };

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        scene_set,
        cmd_rx,
        event_tx,
    ));
    let first = event_rx.recv().await.expect("event");
    assert!(
        matches!(first, Event::SkillsLoaded { .. }),
        "expected SkillsLoaded first, got {first:?}"
    );
    let ev = event_rx.recv().await.expect("event");
    assert!(
        matches!(ev, Event::CustomCommandsLoaded { .. }),
        "expected CustomCommandsLoaded second, got {ev:?}"
    );
    let ev = event_rx.recv().await.expect("event");
    match ev {
        Event::ScenesLoaded { warnings, .. } => {
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains("scene `Plan`"), "{}", warnings[0]);
        }
        other => panic!("expected ScenesLoaded, got {other:?}"),
    }
    drop(cmd_tx);
    let _ = handle.await;
}

/// The builtin scenes materialize at core startup: the picker list carries
/// the code-defined modes (Advisor/Orchestrator/Reviewer) under the built-in
/// default, and a configured scene of the same name merges field-wise over
/// its builtin.
#[tokio::test]
async fn scenes_loaded_lists_the_builtin_scenes_under_the_configured_ones() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let mut scenes = shuvarie_config::ScenesConfig::default();
    scenes.scenes.insert(
        "Draft".into(),
        shuvarie_config::SceneConfig {
            description: Some("draft mode".into()),
            ..Default::default()
        },
    );
    // A same-name builtin redefinition overrides only what it sets.
    let override_kdl = r#"
        scenes {
            scene name="Advisor" {
                description "my advisor"
            }
        }
    "#;
    let user_advisor = shuvarie_config::ScenesConfig::from_kdl(override_kdl).unwrap();
    let mut merged = shuvarie_core::SceneSet {
        scenes,
        warnings: Vec::new(),
    };
    merged.scenes.stack(user_advisor);
    let scene_set = merged;
    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        scene_set,
        cmd_rx,
        event_tx,
    ));
    let _ = event_rx.recv().await.expect("SkillsLoaded");
    let _ = event_rx.recv().await.expect("CustomCommandsLoaded");
    let row_names = match event_rx.recv().await.expect("event") {
        Event::ScenesLoaded { scenes: rows, .. } => rows,
        other => panic!("expected ScenesLoaded, got {other:?}"),
    };
    let expected: Vec<(Option<&str>, &str)> = vec![
        (None, "Default"),
        (Some("Advisor"), "Advisor"),
        (Some("Draft"), "Draft"),
        (Some("Orchestrator"), "Orchestrator"),
        (Some("Reviewer"), "Reviewer"),
    ];
    assert_eq!(
        row_names
            .iter()
            .map(|row| (row.id.as_deref(), row.name.as_str()))
            .collect::<Vec<_>>(),
        expected,
        "the builtins sit under the configured scenes in name order"
    );
    for (name, id, description) in [
        ("Default", None, "Built-in behavior, no scene configured"),
        ("Advisor", Some("Advisor"), "my advisor"),
        (
            "Orchestrator",
            Some("Orchestrator"),
            "Agent orchestration: decompose the task, delegate to subagent workers, verify, integrate",
        ),
        (
            "Reviewer",
            Some("Reviewer"),
            "Code review: read the code, run checks, report findings without applying them",
        ),
    ] {
        let row = row_names
            .iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("{name} row missing"));
        assert_eq!(row.id.as_deref(), id);
        assert_eq!(row.description.as_deref(), Some(description));
        assert!(row.switchable, "{name} is re-enterable mid-session");
    }
    let draft = row_names.iter().find(|row| row.name == "Draft").unwrap();
    assert_eq!(draft.description.as_deref(), Some("draft mode"));
    assert!(
        !draft.switchable,
        "the interlude-less user scene stays start-only"
    );

    drop(cmd_tx);
    let _ = handle.await;
}

fn permissions_for_tests() -> std::sync::Arc<shuvarie_core::permissions::Permissions> {
    std::sync::Arc::new(
        shuvarie_core::permissions::Permissions::build(
            &empty_config().permissions,
            &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        )
        .unwrap(),
    )
}

/// A stdio MCP server config whose command does not exist: connect attempts
/// fail fast (spawn error), keeping the lifecycle tests deterministic.
fn mcp_stdio_only_config(command: &str) -> shuvarie_config::McpConfig {
    shuvarie_config::McpConfig {
        stdio: std::collections::BTreeMap::from([(
            "flaky".to_string(),
            shuvarie_config::McpStdioConfig {
                command: command.to_string(),
                args: Vec::new(),
                envs: Default::default(),
            },
        )]),
        http: Default::default(),
    }
}

fn expect_mcp_status(event: Event) -> Vec<shuvarie_core::McpStatus> {
    match event {
        Event::McpStatus { servers } => servers,
        other => panic!("expected McpStatus, got {other:?}"),
    }
}

#[tokio::test]
async fn mcp_startup_snapshot_lists_configured_servers() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let mut config = empty_config();
    config.tools.mcp = mcp_stdio_only_config("shuvarie-definitely-missing-binary-xyz");

    let handle = tokio::spawn(run(
        config,
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    let servers = recv_skills_loaded(&mut event_rx).await;
    assert_eq!(servers.len(), 1);
    let server = &servers[0];
    assert_eq!(server.name, "flaky");
    assert_eq!(server.transport, "stdio");
    assert_eq!(server.state, shuvarie_core::McpStatusState::Configured);
    assert_eq!(server.tools, 0);
    assert!(server.error.is_none());
    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn mcp_list_reports_snapshot() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    assert!(recv_skills_loaded(&mut event_rx).await.is_empty());
    cmd_tx.send(Command::McpList).await.unwrap();
    assert!(expect_mcp_status(event_rx.recv().await.expect("event")).is_empty());
    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn mcp_reconnect_unknown_server_errors_and_reports_status() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;
    cmd_tx
        .send(Command::McpReconnect {
            name: "nope".into(),
        })
        .await
        .unwrap();
    let ev = event_rx.recv().await.expect("error event");
    match ev {
        Event::McpError { error } => assert!(error.contains("nope"), "{error}"),
        other => panic!("expected McpError, got {other:?}"),
    }
    assert!(expect_mcp_status(event_rx.recv().await.expect("event")).is_empty());
    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn mcp_reconnect_failure_shows_per_server_detail() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let mut config = empty_config();
    config.tools.mcp = mcp_stdio_only_config("shuvarie-definitely-missing-binary-xyz");

    let handle = tokio::spawn(run(
        config,
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    let servers = recv_skills_loaded(&mut event_rx).await;
    assert_eq!(
        servers[0].state,
        shuvarie_core::McpStatusState::Configured,
        "startup does not connect; the server shows as configured"
    );
    cmd_tx
        .send(Command::McpReconnect {
            name: "flaky".into(),
        })
        .await
        .unwrap();
    let ev = event_rx.recv().await.expect("error event");
    match ev {
        Event::McpError { error } => assert!(error.contains("flaky"), "{error}"),
        other => panic!("expected McpError, got {other:?}"),
    }
    let servers = expect_mcp_status(event_rx.recv().await.expect("event"));
    assert_eq!(servers[0].state, shuvarie_core::McpStatusState::Failed);
    assert!(
        servers[0].error.is_some(),
        "the snapshot carries the detail"
    );
    drop(cmd_tx);
    let _ = handle.await;
}

/// A minimal OpenAI-compatible chat-completions mock: any request gets one SSE
/// response whose single text delta carries `reply`, then `data: [DONE]`.
fn spawn_mock_openai(reply: &'static str) -> std::net::SocketAddr {
    spawn_mock_openai_recording(reply, Default::default())
}

/// The same mock, also recording every request body it serves: the captured
/// strings let a test assert what the outgoing request carried (e.g. an
/// injected scene interlude).
fn spawn_mock_openai_recording(
    reply: &'static str,
    bodies: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> std::net::SocketAddr {
    spawn_mock_openai_chunks(vec![reply.to_string()], bodies)
}

/// A streaming mock that splits the reply across one SSE delta per element of
/// `chunks`, so a test can produce more stream items than a helper's activity
/// channel buffers.
fn spawn_mock_openai_chunks(
    chunks: Vec<String>,
    bodies: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            use std::io::{Read, Write};
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            while header_end.is_none() {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
                header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
            }
            if let Some(end) = header_end {
                let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.trim() == "content-length" {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while buf.len() < end + length {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                }
                bodies
                    .lock()
                    .expect("request sink poisoned")
                    .push(String::from_utf8_lossy(&buf[end..]).into_owned());
            }
            let mut sse = String::new();
            for chunk in &chunks {
                let content = serde_json::to_string(chunk).expect("json string");
                sse.push_str(&format!(
                    "data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{content}}}}}]}}\n\n"
                ));
            }
            sse.push_str(
                "data: {\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                 data: [DONE]\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    addr
}

/// The `ui.title` `auto-gen` switch: the session is created with a built-in
/// title, and the configured provider's model drafts the real title in a
/// background call once the first prompt is in.
#[tokio::test]
async fn auto_gen_drafts_the_session_title_after_the_first_user_prompt() {
    let addr = spawn_mock_openai("Mocked title");
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    let mut config = empty_config();
    config.ui.title = TitleConfig {
        auto_gen: true,
        model: Some("test-model".into()),
        ..TitleConfig::default()
    };

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        config,
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "hello world".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    // The session is created with a built-in title, and a later
    // `SessionTitleChanged` upgrades it to the model's reply.
    let mut provisional: Option<String> = None;
    let mut generated: Option<String> = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while generated.is_none() {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for title events")
            .expect("core task ended");
        match ev {
            Event::SessionCreated { title, .. } => provisional = Some(title),
            Event::SessionTitleChanged { title, .. } => generated = Some(title),
            _ => {}
        }
    }
    assert_builtin_title(provisional.as_deref().expect("provisional title"));
    assert_eq!(generated.as_deref(), Some("Mocked title"));

    drop(cmd_tx);
    let _ = handle.await;
}

/// The default policy (no `auto-gen`) never spawns a title generation:
/// the built-in title stands and no `SessionTitleChanged` is ever sent.
#[tokio::test]
async fn default_title_policy_never_triggers_generation() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        empty_config(),
        dead_endpoint_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "hello world".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    let mut saw_created = false;
    while !saw_created {
        let ev = event_rx.recv().await.expect("core task ended");
        if let Event::SessionCreated { title, .. } = ev {
            assert_builtin_title(&title);
            saw_created = true;
        }
    }

    // The turn itself fails against the dead endpoint; no title generation
    // runs for this policy, so no title change may arrive in the window.
    let drain = tokio::time::timeout(std::time::Duration::from_millis(300), async {
        while let Some(ev) = event_rx.recv().await {
            if matches!(ev, Event::SessionTitleChanged { .. }) {
                panic!("title generation ran under the default policy");
            }
        }
    })
    .await;
    assert!(
        drain.is_err(),
        "no SessionTitleChanged under the default policy"
    );

    drop(cmd_tx);
    let _ = handle.await;
}

/// The `gen-title` command drafts the session title on demand from the
/// active path's first user prompt — even with `auto-gen` off.
#[tokio::test]
async fn gen_title_command_drafts_the_title_from_the_first_prompt() {
    let addr = spawn_mock_openai("Mocked title");
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    // Default config: `auto-gen` off, so only the manual command may draft.
    let mut config = empty_config();
    config.ui.title.model = Some("test-model".into());

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        config,
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "hello world".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    let mut saw_created = false;
    while !saw_created {
        let ev = event_rx.recv().await.expect("core task ended");
        if let Event::SessionCreated { title, .. } = ev {
            assert_builtin_title(&title);
            saw_created = true;
        }
    }

    cmd_tx.send(Command::GenTitle).await.unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let changed = loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for the generated title")
            .expect("core task ended");
        if let Event::SessionTitleChanged { title, .. } = ev {
            break title;
        }
    };
    assert_eq!(changed, "Mocked title");

    drop(cmd_tx);
    let _ = handle.await;
}

/// A streamed title reply with more deltas than the helper's activity channel
/// buffers still lands the generated title: the title call consumes none of
/// that activity, so it must not block the worker on a full channel.
#[tokio::test]
async fn auto_gen_title_survives_a_multi_chunk_streamed_reply() {
    let mut chunks = vec!["Mocked title\n".to_string()];
    chunks.extend(vec!["x".to_string(); 64]);
    let addr = spawn_mock_openai_chunks(chunks, Default::default());
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    let mut config = empty_config();
    config.ui.title = TitleConfig {
        auto_gen: true,
        model: Some("test-model".into()),
        ..TitleConfig::default()
    };

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        config,
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "hello world".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let generated = loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for the generated title")
            .expect("core task ended");
        if let Event::SessionTitleChanged { title, .. } = ev {
            break title;
        }
    };
    assert_eq!(generated, "Mocked title");

    drop(cmd_tx);
    let _ = handle.await;
}

/// A provider failure inside the title call surfaces as a `TitleError` (the
/// TUI's status-bar notice) instead of vanishing into the built-in title.
#[tokio::test]
async fn gen_title_reports_a_provider_failure() {
    let mut connections = empty_connections();
    connections.providers.insert(
        "dead".into(),
        ProviderConfig::new(
            "dead",
            "openai-compat",
            Some("sk-test".into()),
            Some("http://127.0.0.1:9/v1".into()),
        ),
    );
    connections.active = Some(Active {
        provider: "dead".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    let mut config = empty_config();
    config.ui.title.model = Some("test-model".into());

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        config,
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "hello world".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    let mut saw_created = false;
    while !saw_created {
        let ev = event_rx.recv().await.expect("core task ended");
        saw_created = matches!(ev, Event::SessionCreated { .. });
    }
    cmd_tx.send(Command::GenTitle).await.unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let error = loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for the title error")
            .expect("core task ended");
        if let Event::TitleError { error } = ev {
            break error;
        }
    };
    assert!(error.contains("title"), "unexpected title error: {error}");

    drop(cmd_tx);
    let _ = handle.await;
}

/// The `gen-title` command's guards: without a session it reports
/// `no active session`, with a session but no user prompt yet it reports
/// `no user prompt yet`, and with a title provider that resolves no model
/// it reports that no model is available.
#[tokio::test]
async fn gen_title_command_reports_guards_and_resolve_failures() {
    let addr = spawn_mock_openai("Mocked title");
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    // A configured provider connection that does not exist:
    // `resolve_model` never finds it.
    let mut config = empty_config();
    config.ui.title.provider = Some("ghost".into());

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        config,
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    // No session yet: the core reports the guard instead of drafting.
    cmd_tx.send(Command::GenTitle).await.unwrap();
    next_session_error(&mut event_rx, "no active session").await;

    // A fresh session with no prompt on it: the command still refuses.
    cmd_tx.send(Command::NewSession).await.unwrap();
    cmd_tx.send(Command::GenTitle).await.unwrap();
    next_session_error(&mut event_rx, "no user prompt yet").await;

    // With a first prompt on the session, the resolve failure surfaces.
    cmd_tx
        .send(Command::SendMessage {
            content: "hello world".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    let mut saw_created = false;
    while !saw_created {
        let ev = event_rx.recv().await.expect("core task ended");
        saw_created = matches!(ev, Event::SessionCreated { .. });
    }
    cmd_tx.send(Command::GenTitle).await.unwrap();
    next_title_error(&mut event_rx, "no model available for title generation").await;

    drop(cmd_tx);
    let _ = handle.await;
}

/// Drain events until the next `TitleError` (the status-bar notice), which must
/// carry `expected`.
async fn next_title_error(event_rx: &mut tokio::sync::mpsc::Receiver<Event>, expected: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for the gen-title error")
            .expect("core task ended");
        if let Event::TitleError { error } = ev {
            assert_eq!(error, expected, "unexpected title error");
            return;
        }
    }
}

/// Drain events until the next `SessionError`, which must carry `expected`.
async fn next_session_error(event_rx: &mut tokio::sync::mpsc::Receiver<Event>, expected: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for the gen-title error")
            .expect("core task ended");
        if let Event::SessionError { error } = ev {
            assert_eq!(error, expected, "unexpected session error");
            return;
        }
    }
}

#[tokio::test]
async fn ping_pong() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx.send(Command::Ping).await.unwrap();
    recv_skills_loaded(&mut event_rx).await;
    let ev = event_rx.recv().await.expect("event");
    assert!(matches!(ev, Event::Pong));
    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn add_provider_emits_saved() {
    // Both paths are set: a `None` makes `persist` fall back to the real
    // user config dir (`config.save()`), clobbering the user's files.
    let connections_path = temp_connections_path("add-provider");
    let config_path = temp_config_path("add-provider");
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        Some(config_path.clone()),
        Some(connections_path.clone()),
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx
        .send(Command::AddProvider {
            id: "shuvarie-test-add".into(),
            config: ProviderConfig::new("shuvarie-test-add", "ollama", None, None),
        })
        .await
        .unwrap();

    let mut saw_saved = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::ConfigSaved) => {
                saw_saved = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_saved, "expected ConfigSaved event");

    let loaded = Connections::load_from(&connections_path).expect("load persisted connections");
    assert!(
        loaded.providers.contains_key("shuvarie-test-add"),
        "provider persisted to the temp connections path"
    );
    drop(cmd_tx);
    let _ = handle.await;
    let _ = std::fs::remove_file(connections_path);
    let _ = std::fs::remove_file(config_path);
}

#[tokio::test]
async fn set_ui_theme_persists_ui_theme() {
    // The core task persists to the given config path; assert the event is
    // emitted and `ui.theme` lands in the temp config file. Both paths are
    // set: a `None` makes `persist` fall back to the real user connections
    // file (`connections.save()`), clobbering the user's API keys.
    let config_path = temp_config_path("set-ui-theme");
    let connections_path = temp_connections_path("set-ui-theme");
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        Some(config_path.clone()),
        Some(connections_path.clone()),
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx
        .send(Command::SetUiTheme {
            pref: Some("Kanagawa:wave".into()),
        })
        .await
        .unwrap();

    let mut saw_saved = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::ConfigSaved) => {
                saw_saved = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_saved, "expected ConfigSaved event");

    let loaded = Config::load_from(&config_path).expect("load persisted config");
    assert_eq!(loaded.ui.theme.as_deref(), Some("Kanagawa:wave"));

    // Re-selecting the unset default clears the key again.
    cmd_tx
        .send(Command::SetUiTheme { pref: None })
        .await
        .unwrap();
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::ConfigSaved) => break,
            Some(_) => {}
            None => break,
        }
    }
    let loaded = Config::load_from(&config_path).expect("load persisted config");
    assert_eq!(loaded.ui.theme, None, "the unset default is cleared");

    drop(cmd_tx);
    let _ = handle.await;
    let _ = std::fs::remove_file(config_path);
    let _ = std::fs::remove_file(connections_path);
}

#[tokio::test]
async fn remove_provider_clears_active() {
    let connections_path = temp_connections_path("remove-provider");
    let config_path = temp_config_path("remove-provider");
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let mut connections = empty_connections();
    connections
        .providers
        .insert("p1".into(), ProviderConfig::new("p1", "ollama", None, None));
    connections.active = Some(Active {
        provider: "p1".into(),
        model: None,
        variant: None,
        subagent_model: None,
    });

    let handle = tokio::spawn(run(
        empty_config(),
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        Some(config_path.clone()),
        Some(connections_path.clone()),
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx
        .send(Command::RemoveProvider { name: "p1".into() })
        .await
        .unwrap();

    let mut saved = false;
    for _ in 0..5 {
        if matches!(event_rx.recv().await, Some(Event::ConfigSaved)) {
            saved = true;
            break;
        }
    }
    assert!(saved);

    let loaded = Connections::load_from(&connections_path).expect("load persisted connections");
    assert!(
        !loaded.providers.contains_key("p1") && loaded.active.is_none(),
        "removal persisted to the temp connections path"
    );
    drop(cmd_tx);
    let _ = handle.await;
    let _ = std::fs::remove_file(connections_path);
    let _ = std::fs::remove_file(config_path);
}

#[tokio::test]
async fn send_message_without_active_provider_emits_error() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;
    cmd_tx
        .send(Command::SendMessage {
            content: "hello".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    let mut saw_error = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::StreamError { .. }) => {
                saw_error = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(
        saw_error,
        "expected StreamError for missing active provider"
    );
    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn cancel_with_no_active_stream_keeps_task_alive() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx.send(Command::CancelStream).await.unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();

    recv_skills_loaded(&mut event_rx).await;
    let ev = event_rx.recv().await.expect("event");
    assert!(
        matches!(ev, Event::Pong),
        "task must survive a no-op cancel"
    );
    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn send_while_streaming_is_steered() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        dead_endpoint_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx
        .send(Command::SendMessage {
            content: "first".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    cmd_tx
        .send(Command::SendMessage {
            content: "second".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    recv_skills_loaded(&mut event_rx).await;
    let mut saw_steered = false;
    for _ in 0..8 {
        match event_rx.recv().await {
            Some(Event::PromptSteered { content }) => {
                assert_eq!(content, "second");
                saw_steered = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_steered, "expected the second send to be steered");
    cmd_tx.send(Command::CancelStream).await.unwrap();
    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn steered_recall_round_trip() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);

    let handle = tokio::spawn(run(
        empty_config(),
        dead_endpoint_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx
        .send(Command::SendMessage {
            content: "first".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    cmd_tx
        .send(Command::SendMessage {
            content: "second".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    let mut steered = 0;
    for _ in 0..10 {
        match event_rx.recv().await {
            Some(Event::PromptSteered { content }) => {
                assert_eq!(content, "second");
                steered += 1;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert_eq!(steered, 1, "expected the second send to be steered");

    cmd_tx
        .send(Command::RecallSteered { stacked: true })
        .await
        .unwrap();
    let mut recalled = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::SteeredRecalled { stacked, content }) => {
                assert!(stacked);
                assert_eq!(content.as_deref(), Some("second"));
                recalled = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(recalled, "expected the steered prompt to be recalled");

    cmd_tx
        .send(Command::RecallSteered { stacked: false })
        .await
        .unwrap();
    let mut empty_recall = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::SteeredRecalled { content, .. }) => {
                assert!(content.is_none(), "queue was drained by the first recall");
                empty_recall = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(empty_recall, "expected an empty-queue recall reply");

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn cancel_dispatches_first_steered_prompt() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);

    let handle = tokio::spawn(run(
        empty_config(),
        dead_endpoint_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx
        .send(Command::SendMessage {
            content: "first".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    cmd_tx
        .send(Command::SendMessage {
            content: "second".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    let mut steered = false;
    for _ in 0..10 {
        match event_rx.recv().await {
            Some(Event::PromptSteered { content }) => {
                assert_eq!(content, "second");
                steered = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(steered, "expected the second send to be steered");

    // Wait for the retry wait to be scheduled: the stream task is gone by
    // then, so the cancel lands on a stable busy state and reliably takes the
    // retry-cancel path (cancelling between the task ending and its outcome
    // being processed would leave the queue to the next window instead).
    let mut retrying = false;
    for _ in 0..10 {
        match event_rx.recv().await {
            Some(Event::RetryScheduled { .. }) => {
                retrying = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(retrying, "expected a scheduled retry for the dead endpoint");

    cmd_tx.send(Command::CancelStream).await.unwrap();
    let mut dispatched = false;
    for _ in 0..10 {
        match event_rx.recv().await {
            Some(Event::TurnStarted {
                content, steered, ..
            }) => {
                assert!(steered, "dispatch must be flagged as steered");
                assert_eq!(content, "second");
                dispatched = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(dispatched, "cancel must dispatch the first steered prompt");

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn new_session_clears_steered_queue() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);

    let handle = tokio::spawn(run(
        empty_config(),
        dead_endpoint_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx
        .send(Command::SendMessage {
            content: "first".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    cmd_tx
        .send(Command::SendMessage {
            content: "second".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    let mut retrying = false;
    // The startup events (skills, custom commands, scenes, MCP) ride the same
    // channel; leave room for them.
    for _ in 0..12 {
        match event_rx.recv().await {
            Some(Event::RetryScheduled { .. }) => {
                retrying = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(retrying, "expected a scheduled retry for the dead ollama");

    cmd_tx.send(Command::NewSession).await.unwrap();
    let mut cleared = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::SteeredCleared) => {
                cleared = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(cleared, "a session-level transition must wipe the queue");

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn send_message_persists_session_and_messages() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let mut connections = empty_connections();
    connections.providers.insert(
        "ollama".into(),
        ProviderConfig::new("ollama", "ollama", None, None),
    );
    connections.active = Some(Active {
        provider: "ollama".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });

    let store = Store::open_in_memory().await.unwrap();
    let store_clone = store.clone();
    // Disable connection retries: the missing ollama must surface as an
    // immediate `StreamError` instead of a `RetryScheduled` wait.
    let mut config = empty_config();
    config.retry.max_retries = 0;
    let handle = tokio::spawn(run(
        config,
        connections,
        store_clone,
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));

    cmd_tx
        .send(Command::SendMessage {
            content: "hello world".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    // Wait for the stream error (no real ollama running) after the session row is created.
    recv_skills_loaded(&mut event_rx).await;
    let mut saw_error = false;
    for _ in 0..8 {
        match event_rx.recv().await {
            Some(Event::StreamError { error }) if error.contains("failed to") => {
                saw_error = true;
                break;
            }
            Some(Event::SessionStarted) => {}
            Some(Event::StreamError { .. }) => {
                saw_error = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_error, "expected a stream error for missing ollama");

    let mut store = store;
    let sessions = store.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1, "session row created on first message");
    assert_builtin_title(&sessions[0].title);
    assert_eq!(sessions[0].message_count, 1, "user message persisted");
    let loaded = store.load_session(sessions[0].id).await.unwrap();
    assert_eq!(loaded.messages.len(), 1);
    assert_eq!(loaded.messages[0].content, "hello world");

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn load_current_emits_session_loaded_on_startup() {
    let mut store = Store::open_in_memory().await.unwrap();
    store
        .create_session("existing", Some("ollama"), Some("model"), None)
        .await
        .unwrap();

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        store.clone(),
        StartupSession::MostRecent,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));

    cmd_tx.send(Command::Ping).await.unwrap();

    recv_skills_loaded(&mut event_rx).await;
    let mut saw_loaded = false;
    for _ in 0..3 {
        match event_rx.recv().await {
            Some(Event::SessionLoaded { title, .. }) => {
                assert_eq!(title, "existing");
                saw_loaded = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_loaded, "expected SessionLoaded for --current startup");

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn load_session_by_uuid_on_startup() {
    let mut store = Store::open_in_memory().await.unwrap();
    store
        .create_session("other", Some("ollama"), Some("model"), None)
        .await
        .unwrap();
    let target = store
        .create_session("target", Some("ollama"), Some("model"), None)
        .await
        .unwrap();

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        store.clone(),
        StartupSession::Session(target),
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));

    cmd_tx.send(Command::Ping).await.unwrap();

    recv_skills_loaded(&mut event_rx).await;
    let mut saw_loaded = false;
    for _ in 0..3 {
        match event_rx.recv().await {
            Some(Event::SessionLoaded { id, title, .. }) => {
                assert_eq!(id, target);
                assert_eq!(title, "target");
                saw_loaded = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_loaded, "expected SessionLoaded for --session startup");

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn load_missing_session_uuid_on_startup_errors() {
    let mut store = Store::open_in_memory().await.unwrap();
    store
        .create_session("existing", Some("ollama"), Some("model"), None)
        .await
        .unwrap();

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        store.clone(),
        StartupSession::Session(uuid::Uuid::nil()),
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));

    cmd_tx.send(Command::Ping).await.unwrap();

    recv_skills_loaded(&mut event_rx).await;
    let mut saw_error = false;
    for _ in 0..3 {
        match event_rx.recv().await {
            Some(Event::SessionError { error }) => {
                assert!(error.contains("not found"), "unexpected error: {error}");
                saw_error = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_error, "expected SessionError for unknown -s UUID");

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn no_load_current_skips_session_loaded_on_startup() {
    let mut store = Store::open_in_memory().await.unwrap();
    store
        .create_session("existing", Some("ollama"), Some("model"), None)
        .await
        .unwrap();

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        store.clone(),
        StartupSession::None,
        None,
        None,
        std::sync::Arc::new(
            shuvarie_core::permissions::Permissions::build(
                &empty_config().permissions,
                &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            )
            .unwrap(),
        ),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));

    cmd_tx.send(Command::Ping).await.unwrap();

    recv_skills_loaded(&mut event_rx).await;
    let ev = event_rx.recv().await.expect("event");
    assert!(
        matches!(ev, Event::Pong),
        "expected Pong, got {ev:?}; no SessionLoaded without --current"
    );

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn reload_reconstructs_tool_records_at_dense_message_indices() {
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("t", Some("ollama"), Some("model"), None)
        .await
        .unwrap();

    let _user = store
        .append_message(sid, None, shuvarie_llm::Role::User, "hello")
        .await
        .unwrap();
    let user_id = store.load_session(sid).await.unwrap().messages[0].id;
    let assistant = store
        .append_message(sid, Some(user_id), shuvarie_llm::Role::Assistant, "text")
        .await
        .unwrap();
    // `ToolCall.seq` is a per-message tool ordinal (0), not the message seq (1).
    store
        .append_tool_call(
            sid,
            assistant.id,
            0,
            "read_file",
            "{}",
            "out",
            "",
            true,
            false,
            None,
            "",
            None,
            None,
            0,
            "",
        )
        .await
        .unwrap();

    let stored = store.load_session(sid).await.unwrap();
    let session = Session::from_stored(stored);

    assert_eq!(session.messages.len(), 2);
    assert_eq!(session.tool_records.len(), 1);
    // The tool must be attributed to the assistant message's dense index, not
    // the raw tool ordinal.
    assert_eq!(session.tool_records[0].message_id, assistant.id);
    assert_eq!(session.tool_records[0].message_seq, 1);
}

#[tokio::test]
async fn reload_after_resume_maps_tools_to_new_dense_indices() {
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("t", Some("ollama"), Some("model"), None)
        .await
        .unwrap();

    let _user = store
        .append_message(sid, None, shuvarie_llm::Role::User, "hello")
        .await
        .unwrap();
    let user_id = store.load_session(sid).await.unwrap().messages[0].id;
    let first = store
        .append_message(sid, Some(user_id), shuvarie_llm::Role::Assistant, "old")
        .await
        .unwrap();
    store
        .append_tool_call(
            sid, first.id, 0, "grep", "{}", "out", "", true, false, None, "", None, None, 0, "",
        )
        .await
        .unwrap();

    // Simulate an interrupted resume: delete the assistant turn (tool calls
    // + message), walk the leaf back to the user prompt, then re-append a
    // fresh assistant row with a higher seq and its own tool call.
    store.delete_tool_calls_for_message(first.id).await.unwrap();
    store.delete_message(first.id).await.unwrap();
    store.set_active_leaf(sid, Some(user_id)).await.unwrap();
    let second = store
        .append_message(sid, Some(user_id), shuvarie_llm::Role::Assistant, "new")
        .await
        .unwrap();
    store.set_active_leaf(sid, Some(second.id)).await.unwrap();
    store
        .append_tool_call(
            sid,
            second.id,
            0,
            "read_file",
            "{}",
            "out",
            "",
            true,
            false,
            None,
            "",
            None,
            None,
            0,
            "",
        )
        .await
        .unwrap();

    let stored = store.load_session(sid).await.unwrap();
    let session = Session::from_stored(stored);

    assert_eq!(session.messages.len(), 2);
    assert_eq!(session.tool_records.len(), 1);
    assert_eq!(session.tool_records[0].message_id, second.id);
    // The tool must be mapped to the assistant's dense index (1), regardless of
    // the re-append bumping the DB seq above the row count.
    assert_eq!(session.tool_records[0].message_seq, 1);
}

/// A mid-session switch only moves the in-memory scene: the DB persist is
/// deferred to the first request under the new scene, which is also what
/// injects the interlude once. Without a prompt (this test sends none after
/// the switches) every persist stays deferred.
#[tokio::test]
async fn switch_scene_defers_the_persist_and_reports() {
    let mut store = Store::open_in_memory().await.unwrap();
    let mut scenes = shuvarie_config::ScenesConfig::default();
    let with_interlude = |interlude: &str| shuvarie_config::SceneConfig {
        system_prompts: shuvarie_config::SystemPromptsConfig {
            interlude: Some(interlude.into()),
            ..Default::default()
        },
        ..shuvarie_config::SceneConfig::default()
    };
    scenes.scenes.insert(
        "Plan".into(),
        shuvarie_config::SceneConfig {
            description: Some("plan first".into()),
            ..with_interlude("we are in Plan mode")
        },
    );
    scenes.scenes.insert(
        "Default".into(),
        shuvarie_config::SceneConfig {
            description: Some("custom default".into()),
            ..with_interlude("we are in the custom Default")
        },
    );
    scenes.scenes.insert(
        "Draft".into(),
        shuvarie_config::SceneConfig {
            description: Some("no interlude".into()),
            ..shuvarie_config::SceneConfig::default()
        },
    );
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        store.clone(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes,
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    cmd_tx.send(Command::Ping).await.unwrap();
    recv_skills_loaded(&mut event_rx).await;
    let _ = event_rx.recv().await.expect("pong");

    // No session yet: a pre-pick records the scene the session will start
    // under (an interlude-less scene may still start a session).
    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Draft".into()),
        })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    let mut saw_started = false;
    let mut picked = None;
    for _ in 0..6 {
        match event_rx.recv().await {
            Some(Event::SessionStarted) => saw_started = true,
            Some(Event::SceneChanged { name }) => picked = name,
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    assert!(saw_started, "the pre-pick starts an in-memory session");
    assert_eq!(picked.as_deref(), Some("Draft"));

    // The first turn creates the row under the pre-picked scene.
    let ev = tokio::time::timeout(std::time::Duration::from_millis(200), event_rx.recv()).await;
    assert!(
        ev.is_err(),
        "the pre-pick emitted everything before the ping"
    );

    // Create a session, then switch: SceneChanged reports it.
    cmd_tx
        .send(Command::SendMessage {
            content: "hello".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    // SendMessage errors (no provider); wait for the error before switching.
    let mut session_id = None;
    let mut created_scene = None;
    for _ in 0..6 {
        match event_rx.recv().await {
            Some(Event::SessionCreated { id, scene, .. }) => {
                session_id = Some(id);
                created_scene = scene;
            }
            Some(Event::StreamError { .. }) => break,
            Some(_) => {}
            None => panic!("core task ended"),
        }
    }
    assert_eq!(
        created_scene.as_deref(),
        Some("Draft"),
        "SessionCreated reports the scene the session started under"
    );
    {
        let stored = store
            .load_session(session_id.expect("session created"))
            .await
            .unwrap();
        assert_eq!(
            stored.scene.as_deref(),
            Some("Draft"),
            "the row is created under the pre-picked scene"
        );
    }

    // Mid-session, the built-in Default switches back (its hard-coded
    // default interlude keeps it switchable).
    cmd_tx
        .send(Command::SwitchScene { name: None })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    let mut saw_builtin = false;
    for _ in 0..6 {
        match event_rx.recv().await {
            Some(Event::SceneChanged { name }) => {
                assert_eq!(name, None, "the built-in scene switches by identity");
                saw_builtin = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    assert!(saw_builtin, "the built-in scene is switchable mid-session");
    {
        let stored = store
            .load_session(session_id.expect("session created"))
            .await
            .unwrap();
        assert_eq!(
            stored.scene.as_deref(),
            Some("Draft"),
            "the switch only moved the in-memory scene: the persist waits for \
             the first prompt under it"
        );
    }

    // An interlude-bearing configured scene switches mid-session.
    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Plan".into()),
        })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    let mut saw_changed = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::SceneChanged { name }) => {
                assert_eq!(name.as_deref(), Some("Plan"));
                saw_changed = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    assert!(saw_changed, "SceneChanged reported");

    // Re-selecting the current scene is a no-op even mid-session.
    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Plan".into()),
        })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    for _ in 0..6 {
        match event_rx.recv().await {
            Some(Event::SceneChanged { .. }) => {
                panic!("re-selecting the current scene must be a no-op")
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }

    // A configured scene named "Default" switches by identity — it must not
    // collapse into the built-in scene.
    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Default".into()),
        })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    let mut saw_custom_default = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::SceneChanged { name }) => {
                assert_eq!(name.as_deref(), Some("Default"));
                saw_custom_default = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    assert!(saw_custom_default, "the configured Default was switched to");

    // No prompt was sent after the switches: every persist stayed deferred
    // and the row still holds the scene the last prompt announced.
    let stored = store
        .load_session(session_id.expect("session created"))
        .await
        .unwrap();
    assert_eq!(stored.scene.as_deref(), Some("Draft"));
    drop(cmd_tx);
    let _ = handle.await;
}

/// The scene announce: a mid-session switch defers the persist to the first
/// request under the new scene, which is also the only one that carries the
/// interlude.
#[tokio::test]
async fn the_interlude_announces_a_mid_session_switch_once() {
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let addr = spawn_mock_openai_recording("done", bodies.clone());
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    let mut scenes = shuvarie_config::ScenesConfig::default();
    scenes.scenes.insert(
        "Plan".into(),
        shuvarie_config::SceneConfig {
            description: Some("plan first".into()),
            system_prompts: shuvarie_config::SystemPromptsConfig {
                interlude: Some("we are in Plan mode".into()),
                ..Default::default()
            },
            ..shuvarie_config::SceneConfig::default()
        },
    );
    let mut store = Store::open_in_memory().await.unwrap();
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        empty_config(),
        connections,
        store.clone(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes,
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    // The `Event::StreamDone` of a turn precedes the run loop's internal
    // outcome handling by a beat; give it a moment so the next command is
    // not refused as busy.
    async fn drain_turn(event_rx: &mut tokio::sync::mpsc::Receiver<Event>) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
                .await
                .expect("timed out waiting for the turn to finish")
                .expect("core task ended");
            if matches!(ev, Event::StreamDone { .. }) {
                break;
            }
        }
    }
    async fn settle(event_rx: &mut tokio::sync::mpsc::Receiver<Event>) {
        drain_turn(event_rx).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    fn chat_bodies(bodies: &[String]) -> Vec<&str> {
        bodies
            .iter()
            .filter(|b| b.contains("\"messages\""))
            .map(|b| b.as_str())
            .collect()
    }

    // Turn 1: the session starts under no scene — a session does not
    // announce its own beginning, so no interlude rides the first request.
    cmd_tx
        .send(Command::SendMessage {
            content: "one".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    settle(&mut event_rx).await;

    // Mid-session switch to Plan: only the in-memory scene moves; the row
    // still holds the scene of the previous prompt.
    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Plan".into()),
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for SceneChanged")
            .expect("core task ended");
        match ev {
            Event::SceneChanged { name } => {
                assert_eq!(name.as_deref(), Some("Plan"));
                break;
            }
            Event::SceneError { error } => panic!("switch refused: {error}"),
            _ => {}
        }
    }
    let sid = store
        .most_recent_session()
        .await
        .unwrap()
        .expect("session row");
    assert_eq!(
        sid.scene, None,
        "the switch does not persist until the next prompt"
    );

    // Turn 2: the first request under Plan announces the switch — the
    // interlude rides it and the row now carries the scene.
    cmd_tx
        .send(Command::SendMessage {
            content: "two".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    settle(&mut event_rx).await;
    {
        let stored = store.load_session(sid.id).await.unwrap();
        assert_eq!(
            stored.scene.as_deref(),
            Some("Plan"),
            "the first prompt under the scene announces it"
        );
    }
    {
        let bodies = bodies.lock().unwrap();
        // The mock also serves the embedding requests that index each
        // message; only the chat-completions bodies (they carry the
        // `messages` array) assert the interlude.
        let chat = chat_bodies(&bodies);
        assert_eq!(chat.len(), 2, "one chat request per turn");
        assert!(
            !chat[0].contains("we are in Plan mode"),
            "the session started under its scene: no interlude on request 1"
        );
        assert!(
            chat[1].contains("we are in Plan mode"),
            "the first request after the switch carries the interlude"
        );
    }

    // Turn 3: later requests run interlude-free.
    cmd_tx
        .send(Command::SendMessage {
            content: "three".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    settle(&mut event_rx).await;
    {
        let bodies = bodies.lock().unwrap();
        let chat = chat_bodies(&bodies);
        assert_eq!(chat.len(), 3);
        assert!(
            !chat[2].contains("we are in Plan mode"),
            "the interlude is a one-shot announce, not a per-request wrap"
        );
    }

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn switch_scene_refuses_unknown_names() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    cmd_tx.send(Command::Ping).await.unwrap();
    recv_skills_loaded(&mut event_rx).await;
    let _ = event_rx.recv().await.expect("pong");

    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Ghost".into()),
        })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    let mut saw_error = false;
    for _ in 0..5 {
        match event_rx.recv().await {
            Some(Event::SceneError { error }) => {
                assert!(error.contains("unknown scene"), "{error}");
                saw_error = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    assert!(saw_error, "SceneError reported");
    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn switch_scene_requires_interlude_mid_session() {
    let mut scenes = shuvarie_config::ScenesConfig::default();
    scenes.scenes.insert(
        "Draft".into(),
        shuvarie_config::SceneConfig {
            description: Some("no interlude".into()),
            ..shuvarie_config::SceneConfig::default()
        },
    );
    scenes.scenes.insert(
        "Plan".into(),
        shuvarie_config::SceneConfig {
            system_prompts: shuvarie_config::SystemPromptsConfig {
                interlude: Some("we are in Plan mode".into()),
                ..Default::default()
            },
            ..shuvarie_config::SceneConfig::default()
        },
    );
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes,
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    cmd_tx.send(Command::Ping).await.unwrap();
    recv_skills_loaded(&mut event_rx).await;
    let _ = event_rx.recv().await.expect("pong");

    // A fresh session (no messages yet) may enter an interlude-less scene.
    cmd_tx.send(Command::NewSession).await.unwrap();
    loop {
        match event_rx.recv().await {
            Some(Event::SessionStarted) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Draft".into()),
        })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    let mut saw_changed = false;
    for _ in 0..6 {
        match event_rx.recv().await {
            Some(Event::SceneChanged { name }) => {
                assert_eq!(name.as_deref(), Some("Draft"));
                saw_changed = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    assert!(saw_changed, "a fresh session enters any scene");

    // With messages on the path, moving to the interlude-bearing scene
    // still works…
    cmd_tx
        .send(Command::SendMessage {
            content: "hello".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    for _ in 0..8 {
        match event_rx.recv().await {
            Some(Event::StreamError { .. }) => break,
            Some(_) => {}
            None => panic!("core task ended"),
        }
    }
    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Plan".into()),
        })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    for _ in 0..6 {
        match event_rx.recv().await {
            Some(Event::SceneChanged { name }) => {
                assert_eq!(name.as_deref(), Some("Plan"));
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    // …and the interlude-less scene no longer does.
    cmd_tx
        .send(Command::SwitchScene {
            name: Some("Draft".into()),
        })
        .await
        .unwrap();
    cmd_tx.send(Command::Ping).await.unwrap();
    let mut saw_error = false;
    for _ in 0..6 {
        match event_rx.recv().await {
            Some(Event::SceneError { error }) => {
                assert!(error.contains("no interlude"), "{error}");
                assert!(error.contains("Draft"), "{error}");
                saw_error = true;
            }
            Some(Event::Pong) => break,
            Some(_) => {}
            None => panic!("core task stopped"),
        }
    }
    assert!(saw_error, "the interlude-less scene is refused mid-session");
    drop(cmd_tx);
    let _ = handle.await;
}

/// Drain events until the turn's `StreamDone`.
async fn drain_until_stream_done(event_rx: &mut tokio::sync::mpsc::Receiver<Event>) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for StreamDone")
            .expect("core task ended");
        if matches!(ev, Event::StreamDone { .. }) {
            return;
        }
    }
}

/// The active path root → tip of a stored session, walked from its leaf.
fn active_path_of(stored: &shuvarie_db::StoredSession) -> Vec<shuvarie_db::StoredMessage> {
    let by_id: std::collections::HashMap<u64, &shuvarie_db::StoredMessage> =
        stored.messages.iter().map(|m| (m.id, m)).collect();
    let mut ids = Vec::new();
    let mut cur = stored.leaf_id;
    while let Some(id) = cur {
        let msg = by_id.get(&id).expect("leaf resolves to a message");
        ids.push((*msg).clone());
        cur = msg.parent_id;
    }
    ids.reverse();
    ids
}

/// A manual `/compact` (with a focus instruction) runs the standard
/// compaction flow: the summary is spliced into the active path at the cut
/// point, the kept tail hangs under it, the leaf returns to the
/// pre-compaction tip so the compacted history stays on the active path, and
/// the summarizer request carries the instruction plus the summary format.
#[tokio::test]
async fn manual_compact_records_a_checkpoint_and_forwards_the_focus() {
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let addr = spawn_mock_openai_recording("Compacted summary.", bodies.clone());
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    let store = Store::open_in_memory().await.unwrap();
    let mut store_handle = store.clone();

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let config = empty_config();
    // The scratch root this test's spill is asserted against, captured before the
    // config moves into the core.
    let transcripts = std::path::PathBuf::from(
        config
            .context
            .transcript_dir
            .clone()
            .expect("a scratch root"),
    );
    let handle = tokio::spawn(run(
        config,
        connections,
        store,
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    // Three short turns: six messages, so the plan keeps the last four and
    // summarizes the first two.
    for prompt in ["first", "second", "third"] {
        cmd_tx
            .send(Command::SendMessage {
                content: prompt.into(),
                attachments: Vec::new(),
                model: None,
            })
            .await
            .unwrap();
        drain_until_stream_done(&mut event_rx).await;
    }

    cmd_tx
        .send(Command::CompactSession {
            instruction: Some("Focus on the migration plan.".into()),
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let (mut started, mut finished, mut compacted) = (false, false, None);
    while compacted.is_none() {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for SessionCompacted")
            .expect("core task ended");
        match ev {
            Event::CompactionStarted => started = true,
            Event::CompactionFinished => finished = true,
            Event::SessionCompacted { session } => compacted = Some(session),
            Event::SessionError { error } => panic!("compaction errored: {error}"),
            _ => {}
        }
    }
    assert!(started, "CompactionStarted brackets the summarizer");
    assert!(finished, "CompactionFinished closes the bracket");
    let session = compacted.expect("SessionCompacted carries the reloaded session");
    let sid = session.id.expect("compacted session has an id");

    let stored = store_handle.load_session(sid).await.unwrap();
    let summaries: Vec<_> = stored.messages.iter().filter(|m| m.summary).collect();
    assert_eq!(summaries.len(), 1, "exactly one summary was appended");
    // The row carries the model's prose and, after it, the footer the compaction
    // generated: what the checkpoint replaced, what it kept, and where the
    // displaced text went.
    let content = &summaries[0].content;
    assert!(
        content.starts_with("Compacted summary."),
        "the model's prose leads: {content}"
    );
    assert!(
        content.contains("<compaction_info replaced_messages=\"2\""),
        "the footer counts the replaced head: {content}"
    );
    assert!(
        content.contains("kept_messages=\"4\""),
        "the footer counts the kept tail: {content}"
    );
    assert!(
        content.trim_end().ends_with("</compaction_info>"),
        "the footer is written last: {content}"
    );
    // The merged body is what a later compaction reads again; the footer must not
    // survive into it.
    assert_eq!(
        shuvarie_core::compaction::body(content),
        "Compacted summary."
    );
    let path = active_path_of(&stored);
    // The transcript is untouched: the checkpoint is a row of its own, off the
    // tree, so the active path still holds every original message and the leaf
    // never moved.
    assert_eq!(path.len(), 6, "the six original messages, nothing inserted");
    assert!(path.iter().all(|m| !m.summary), "no summary on the path");
    assert_eq!(
        summaries[0].parent_id, None,
        "a checkpoint hangs from nothing"
    );
    assert_eq!(stored.leaf_id, Some(path[5].id), "the leaf never moved");
    assert_eq!(path[0].content, "first");
    assert_eq!(path[5].role, shuvarie_db::MsgRole::Assistant);
    // The session points at the checkpoint and at the first message it keeps.
    assert_eq!(stored.summary_id, Some(summaries[0].id));
    assert_eq!(
        stored.summary_cut_id,
        Some(path[2].id),
        "kept from \"second\""
    );
    // The request view is the checkpoint followed by the kept tail; the head it
    // replaced is not sent, though it is still stored.
    let view: Vec<String> = shuvarie_core::Session::from_stored(stored.clone())
        .history_for_send()
        .into_iter()
        .map(|m| m.content)
        .collect();
    assert!(view[0].starts_with("Compacted summary."), "{view:?}");
    // `history_for_send` stops before the pending tip, so the tail is every kept
    // row but the newest.
    let kept: Vec<String> = path[2..path.len() - 1]
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert_eq!(
        view[1..],
        kept[..],
        "the checkpoint leads and the kept tail follows word for word"
    );

    // The spilled region lives where the config pointed, not in the data
    // directory: a test that compacts must not touch a real one.
    let dir = transcripts.join("compaction").join(sid.to_string());
    assert!(
        dir.is_dir(),
        "the displaced region was kept under {}: {content}",
        dir.display()
    );

    // The summarizer request carried the focus instruction and the summary
    // format over a transcript of the summarized head.
    {
        let recorded = bodies.lock().expect("request sink poisoned");
        let last = recorded.last().expect("the compaction call was recorded");
        assert!(last.contains("Focus on the migration plan."), "{last}");
        assert!(last.contains("## Objective"), "{last}");
        assert!(last.contains("### User"), "{last}");
        assert!(!last.contains("third"), "the kept tail is not re-sent");
    }

    drop(cmd_tx);
    let _ = handle.await;
}

/// A second compaction has to fold the first checkpoint in, not re-summarize the
/// whole session: the checkpoint is off the message tree, so the planner is told
/// where to resume rather than looking for a summary row that is no longer there.
#[tokio::test]
async fn a_second_compaction_resumes_from_the_first_checkpoint() {
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let addr = spawn_mock_openai_recording("Compacted summary.", bodies.clone());
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    let store = Store::open_in_memory().await.unwrap();
    let config = empty_config();

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        config,
        connections,
        store,
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    // Three turns, then a compaction that summarizes the first two messages and
    // keeps four.
    for prompt in ["first task", "second task", "third task"] {
        send_and_drain(&cmd_tx, &mut event_rx, prompt).await;
    }
    compact_and_wait(&cmd_tx, &mut event_rx).await;

    // Three more turns put enough rows after the cut for a second pass to have
    // something to summarize.
    for prompt in ["fourth task", "fifth task", "sixth task"] {
        send_and_drain(&cmd_tx, &mut event_rx, prompt).await;
    }
    compact_and_wait(&cmd_tx, &mut event_rx).await;

    drop(cmd_tx);
    let _ = handle.await;

    let chats = recorded_chats(&bodies);
    // Six turns, two summarizer calls: the model answers once per prompt.
    assert_eq!(chats.len(), 8, "requests recorded: {}", chats.len());
    let second = chats.last().expect("the second summarizer call");

    // The first checkpoint's prose rides along as prior context: dropping it is
    // what made a repeated compaction lose the session's distilled memory.
    assert!(
        second.contains("<previous_checkpoint>"),
        "the second pass folds the first checkpoint in: {second}"
    );
    assert!(
        second.contains("Compacted summary."),
        "the first checkpoint's prose is carried forward: {second}"
    );
    // And it does not re-summarize the rows the first checkpoint already
    // replaced, which are still stored but no longer part of the view.
    for compacted in ["first task", "reply-1"] {
        assert!(
            !second.contains(compacted),
            "the already-compacted {compacted:?} is not summarized twice: {second}"
        );
    }
    assert!(
        second.contains("second task"),
        "the rows the first checkpoint kept verbatim are still read: {second}"
    );
}

/// Points the built-in registry's local save at a scratch state directory: a
/// test must never read or write the machine's real `providers.json`. Set once
/// per test binary, before any core task resolves the catalog. The catalog URL
/// points nowhere, so a seed fails fast on a refused connection instead of
/// reaching the hosted registry from a test.
fn isolate_state() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("shuvarie-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: set once for this test process, before the catalog is read.
        unsafe {
            std::env::set_var(shuvarie_config::STATE_HOME_ENV, &dir);
            std::env::set_var("CATALOG_URL", NO_HOSTED_REGISTRY);
        }
    });
}

/// The catalog URL the suite leaves behind: a refused connection, so nothing
/// leaves the machine.
const NO_HOSTED_REGISTRY: &str = "http://127.0.0.1:1/providers.json";

/// A mock registry server: serves `body` as JSON, recording each request's
/// head (path, headers) for assertions. Returns the base URL and the recorded
/// requests.
fn spawn_mock_registry(
    body: &'static str,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            use std::io::{Read, Write};
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            sink.lock()
                .expect("request sink poisoned")
                .push(String::from_utf8_lossy(&buf[..n]).to_lowercase());
            let response = format!(
                "HTTP/1.1 200 ok\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}/providers.json"), requests)
}

/// A config with one custom registry. Each test uses its own registry id:
/// the catalog is a process-global shared by the parallel tests, and ids are
/// merged by name.
fn registry_config(
    name: &str,
    mutate: impl FnOnce(&mut shuvarie_config::CustomRegistry),
) -> Config {
    let mut config = empty_config();
    let mut registry = shuvarie_config::CustomRegistry {
        name: name.into(),
        url: None,
        path: None,
        headers: Vec::new(),
        disabled: false,
        remote_first: false,
    };
    mutate(&mut registry);
    config.registries.custom.push(registry);
    config
}

async fn run_with_config(
    config: Config,
) -> (
    tokio::sync::mpsc::Sender<Command>,
    tokio::sync::mpsc::Receiver<Event>,
    tokio::task::JoinHandle<()>,
) {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        config,
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    (cmd_tx, event_rx, handle)
}

/// Waits until `ready` holds, for a startup fetch the core only time-boxes: a
/// loaded machine can report its first event before the fetch finishes, and the
/// fetch lands whenever it lands.
async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ready() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// A remote-first custom registry is fetched once at startup, before any
/// event, so its snapshot is loaded by the time the first event arrives.
#[tokio::test]
async fn remote_first_custom_registry_fetches_at_startup() {
    let (url, requests) =
        spawn_mock_registry("[{\"name\":\"Acme\",\"id\":\"acme-remote\",\"models\":[]}]");
    let (cmd_tx, mut event_rx, handle) = run_with_config(registry_config("acme-rf", |registry| {
        registry.url = Some(url);
        registry.remote_first = true;
    }))
    .await;
    recv_skills_loaded(&mut event_rx).await;

    wait_until("the startup fetch", || {
        shuvarie_core::catalog::registry_catalog("acme-rf")
            .remote
            .is_some()
    })
    .await;
    let snapshot = shuvarie_core::catalog::registry_catalog("acme-rf");
    assert_eq!(snapshot.id, "acme-rf");
    assert_eq!(
        snapshot.remote.map(|providers| providers.len()),
        Some(1),
        "the remote-first fetch ran before the startup events"
    );
    assert!(!requests.lock().unwrap().is_empty(), "one fetch");

    drop(cmd_tx);
    let _ = handle.await;
}

/// `Command::SyncRegistry` for a custom registry reports the loaded snapshot
/// tagged with the registry id.
#[tokio::test]
async fn fetch_registry_command_reports_the_configured_registry() {
    let (url, _requests) =
        spawn_mock_registry("[{\"name\":\"Acme\",\"id\":\"acme-remote\",\"models\":[]}]");
    let (cmd_tx, mut event_rx, handle) =
        run_with_config(registry_config("acme-fetch", |registry| {
            registry.url = Some(url);
        }))
        .await;
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SyncRegistry {
            source: shuvarie_core::catalog::RegistrySource::Online,
            registry: "acme-fetch".into(),
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
        .await
        .expect("timed out waiting for the registry event")
        .expect("core task ended");
    match ev {
        Event::RegistryLoaded {
            registry,
            providers,
        } => {
            assert_eq!(registry, "acme-fetch");
            assert_eq!(providers.len(), 1);
            assert_eq!(providers[0].id.0, "acme-remote");
        }
        other => panic!("expected RegistryLoaded, got {other:?}"),
    }

    drop(cmd_tx);
    let _ = handle.await;
}

/// A disabled registry is not registered at all: fetching its id is refused
/// as unknown, and no HTTP request is attempted.
#[tokio::test]
async fn fetch_registry_command_refuses_a_disabled_registry() {
    let (url, requests) =
        spawn_mock_registry("[{\"name\":\"Acme\",\"id\":\"acme-remote\",\"models\":[]}]");
    let (cmd_tx, mut event_rx, handle) =
        run_with_config(registry_config("acme-sleepy", |registry| {
            registry.url = Some(url);
            registry.disabled = true;
        }))
        .await;
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SyncRegistry {
            source: shuvarie_core::catalog::RegistrySource::Online,
            registry: "acme-sleepy".into(),
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
        .await
        .expect("timed out waiting for the registry event")
        .expect("core task ended");
    match ev {
        Event::RegistryError { registry, error } => {
            assert_eq!(registry, "acme-sleepy");
            assert!(error.contains("unknown registry"), "{error}");
        }
        other => panic!("expected RegistryError, got {other:?}"),
    }
    assert_eq!(requests.lock().unwrap().len(), 0, "no fetch was attempted");

    drop(cmd_tx);
    let _ = handle.await;
}

/// An unknown registry id is refused as unknown.
#[tokio::test]
async fn fetch_registry_command_refuses_an_unknown_registry() {
    let (cmd_tx, mut event_rx, handle) = run_with_config(empty_config()).await;
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SyncRegistry {
            source: shuvarie_core::catalog::RegistrySource::Online,
            registry: "nowhere".into(),
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
        .await
        .expect("timed out waiting for the registry event")
        .expect("core task ended");
    match ev {
        Event::RegistryError { registry, error } => {
            assert_eq!(registry, "nowhere");
            assert!(error.contains("unknown registry"), "{error}");
        }
        other => panic!("expected RegistryError, got {other:?}"),
    }

    drop(cmd_tx);
    let _ = handle.await;
}

/// `Command::SyncRegistry` for the built-in registry syncs it from Selune's
/// bundled catalog and reports the providers it now holds.
#[tokio::test]
async fn fetch_registry_command_syncs_the_builtin_catalog() {
    let (cmd_tx, mut event_rx, handle) = run_with_config(empty_config()).await;
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SyncRegistry {
            registry: shuvarie_core::catalog::SELUNE_REGISTRY.into(),
            source: shuvarie_core::catalog::RegistrySource::Builtin,
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
        .await
        .expect("timed out waiting for the registry event")
        .expect("core task ended");
    match ev {
        Event::RegistryLoaded {
            registry,
            providers,
        } => {
            assert_eq!(registry, shuvarie_core::catalog::SELUNE_REGISTRY);
            assert!(!providers.is_empty(), "the bundled catalog holds providers");
        }
        other => panic!("expected RegistryLoaded, got {other:?}"),
    }

    drop(cmd_tx);
    let _ = handle.await;
}

/// With no summarizable span (at most the minimum tail), a manual compaction
/// reports `nothing to compact` instead of calling the summarizer.
#[tokio::test]
async fn manual_compact_without_enough_history_reports_nothing_to_compact() {
    let addr = spawn_mock_openai("reply");
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        empty_config(),
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "hello".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    drain_until_stream_done(&mut event_rx).await;

    cmd_tx
        .send(Command::CompactSession { instruction: None })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for the refusal")
            .expect("core task ended");
        match ev {
            Event::SessionError { error } => {
                assert!(error.contains("nothing to compact"), "{error}");
                break;
            }
            Event::CompactionStarted | Event::CompactionFinished => {}
            _ => {}
        }
    }

    drop(cmd_tx);
    let _ = handle.await;
}

/// A real 2×2 PNG encoded in-test: the ingest sniffs it and passes an
/// already-fitting file through byte-for-byte.
fn tiny_png() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("png encode");
    out.into_inner()
}

/// The 1x1 PNG is a real decodable image; the ingest passes an
/// already-fitting file through byte-for-byte, so its base64 appears in the
/// outgoing request unmodified.
///
/// A full send with attachments: the image rides the OpenAI wire as a
/// data-URI image part (base64 of the persisted bytes), a text file rides as
/// a `<document>` text part, and the prompt text stays first.
#[tokio::test]
async fn attachments_ride_the_request_as_multimodal_parts() {
    use base64::Engine as _;
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let addr = spawn_mock_openai_recording("seen", bodies.clone());
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        empty_config(),
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("shot.png");
    let image_bytes = tiny_png();
    std::fs::write(&image, &image_bytes).unwrap();
    let note = dir.path().join("note.txt");
    std::fs::write(&note, "plain note").unwrap();

    cmd_tx
        .send(Command::SendMessage {
            content: "describe these".into(),
            attachments: vec![
                image.to_string_lossy().into_owned(),
                note.to_string_lossy().into_owned(),
            ],
            model: None,
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut turn_attachments = Vec::new();
    loop {
        match tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv()).await {
            Ok(Some(ev)) => match ev {
                Event::TurnStarted {
                    attachments,
                    steered,
                    ..
                } => {
                    assert!(!steered, "a fresh submit is not steered");
                    turn_attachments = attachments;
                }
                Event::StreamDone { .. } => break,
                other => {
                    let _ = other;
                }
            },
            Ok(None) => panic!("core task ended"),
            Err(_) => panic!("timed out waiting for the turn"),
        }
    }
    assert!(
        turn_attachments
            .iter()
            .any(|a| a.kind == shuvarie_llm::AttachmentKind::Image),
        "TurnStarted must carry the attachment metadata: {turn_attachments:?}"
    );
    let image_sha = turn_attachments
        .iter()
        .find(|a| a.kind == shuvarie_llm::AttachmentKind::Image)
        .map(|a| a.sha256.clone())
        .unwrap();

    // Media display path: the TUI requests the blobs by hash; the reply must
    // carry the exact persisted bytes (the tiny PNG passed the ingest
    // unmodified), and unknown hashes degrade to `None`.
    cmd_tx
        .send(Command::LoadAttachmentMedia {
            hashes: vec![image_sha.clone(), "not-in-store".into()],
        })
        .await
        .unwrap();
    let items = loop {
        match tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv()).await {
            Ok(Some(Event::AttachmentMedia { items })) => break items,
            Ok(Some(_)) => {}
            Ok(None) => panic!("core task ended"),
            Err(_) => panic!("timed out waiting for the media reply"),
        }
    };
    let fetched = items
        .iter()
        .find(|item| item.sha256 == image_sha)
        .expect("the requested image hash is answered");
    assert_eq!(fetched.bytes.as_deref(), Some(image_bytes.as_slice()));
    assert!(
        items
            .iter()
            .find(|item| item.sha256 == "not-in-store")
            .is_some_and(|item| item.bytes.is_none()),
        "unknown hashes answer with None"
    );

    let captured = bodies.lock().expect("bodies").join("\n---body---\n");
    let expected_data = base64::engine::general_purpose::STANDARD.encode(&image_bytes);
    assert!(
        captured.contains(&format!("data:image/png;base64,{expected_data}")),
        "the image rides as a data uri: {captured}"
    );
    assert!(captured.contains("<document name=\\\"note.txt\\\">\\nplain note\\n</document>"));
    assert!(captured.contains("describe these"), "prompt text present");

    drop(cmd_tx);
    let _ = handle.await;
}

/// A transport without image parts (Copilot, no catalog entry): a fresh send
/// with an image starts the turn (the prompt is already persisted) but fails
/// with the capability error and never streams. Text attachments still ride.
#[tokio::test]
async fn an_image_send_to_a_text_only_transport_reports_the_capability() {
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let addr = spawn_mock_openai_recording("seen", bodies.clone());
    let mut connections = empty_connections();
    // A copilot connection whose base URL answers nothing — the request
    // must never happen.
    connections.providers.insert(
        "copilot".into(),
        ProviderConfig::new(
            "copilot",
            "copilot",
            Some("fake-key".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "copilot".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        empty_config(),
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        shuvarie_core::SceneSet {
            scenes: Default::default(),
            warnings: Vec::new(),
        },
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("shot.png");
    std::fs::write(&image, tiny_png()).unwrap();
    let note = dir.path().join("note.txt");
    std::fs::write(&note, "plain note").unwrap();

    cmd_tx
        .send(Command::SendMessage {
            content: "describe these".into(),
            attachments: vec![
                image.to_string_lossy().into_owned(),
                note.to_string_lossy().into_owned(),
            ],
            model: None,
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for the capability error")
            .expect("core task ended");
        match ev {
            Event::StreamDone { .. } => {
                panic!("nothing may stream to a text-only model with image input");
            }
            Event::StreamError { error } => {
                assert!(
                    error.contains("does not support image attachments"),
                    "{error}"
                );
                break;
            }
            _ => {}
        }
    }
    // Nothing streamed; the model never received anything.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), async {
            loop {
                event_rx.recv().await.expect("core task ended");
            }
        })
        .await
        .is_err(),
        "no events may follow the capability error"
    );
    for body in bodies.lock().expect("bodies").iter() {
        assert!(
            !body.contains("input_image") && !body.contains("\"messages\""),
            "a chat-shaped request reached the mock: {}",
            &body[..body.len().min(240)]
        );
    }
    // Side traffic (core's message-embedding indexing) may hit the endpoint,
    // but no completion request ever did.

    drop(cmd_tx);
    let _ = handle.await;
}

#[tokio::test]
async fn attachment_probe_and_finder_reply_in_order() {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let handle = tokio::spawn(run(
        empty_config(),
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    // The probe: one document, one missing path — replies order-aligned.
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report.rtf");
    std::fs::write(&report, b"{\\rtf1 hello}").unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    cmd_tx
        .send(Command::ProbeAttachments {
            token: 7,
            paths: vec![report.to_string_lossy().into_owned(), "nope.png".into()],
        })
        .await
        .unwrap();
    let event = event_rx.recv().await.expect("event");
    let Event::AttachmentsProbed { token, items } = event else {
        panic!("expected AttachmentsProbed, got {event:?}");
    };
    assert_eq!(token, 7);
    let [document, missing] = items.as_slice() else {
        panic!("two probes expected: {items:?}");
    };
    assert_eq!(document.kind, Some(shuvarie_llm::AttachmentKind::Document));
    assert!(document.size.is_some());
    assert_eq!(
        missing.error.as_deref(),
        Some("missing file"),
        "the missing path probes as an error chip"
    );

    // The finder: a query ranks the directory's files, token intact. The temp
    // dir sits outside the workspace, so hits come back as absolute paths.
    let dir_arg = dir.path().to_string_lossy().into_owned();
    cmd_tx
        .send(Command::SearchAttachments {
            token: 3,
            dir: Some(dir_arg.clone()),
            query: "report".into(),
        })
        .await
        .unwrap();
    let event = event_rx.recv().await.expect("event");
    let Event::AttachmentCandidates {
        token,
        items,
        error,
    } = event
    else {
        panic!("expected AttachmentCandidates, got {event:?}");
    };
    assert_eq!(token, 3);
    assert_eq!(error, None);
    assert_eq!(items, vec![report.to_string_lossy().into_owned()]);

    // The same directory answers again from the cached index — no new walk —
    // and an empty query is a listing rather than no match.
    cmd_tx
        .send(Command::SearchAttachments {
            token: 4,
            dir: Some(dir_arg.clone()),
            query: String::new(),
        })
        .await
        .unwrap();
    let event = event_rx.recv().await.expect("event");
    let Event::AttachmentCandidates {
        token,
        items,
        error,
    } = event
    else {
        panic!("expected AttachmentCandidates, got {event:?}");
    };
    assert_eq!(token, 4);
    assert_eq!(error, None);
    assert_eq!(items, vec![report.to_string_lossy().into_owned()]);

    // A directory that cannot be indexed reports the reason instead of items.
    cmd_tx
        .send(Command::SearchAttachments {
            token: 5,
            dir: Some(format!("{dir_arg}/nope")),
            query: String::new(),
        })
        .await
        .unwrap();
    let event = event_rx.recv().await.expect("event");
    let Event::AttachmentCandidates {
        token,
        items,
        error,
    } = event
    else {
        panic!("expected AttachmentCandidates, got {event:?}");
    };
    assert_eq!(token, 5);
    assert!(items.is_empty(), "{items:?}");
    let error = error.expect("a reason");
    assert!(error.contains("not a directory"), "{error}");

    // The directory prompt's hints: subdirectories of the typed path, completed
    // in the form they were typed.
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::create_dir(dir.path().join("docs-old")).unwrap();
    cmd_tx
        .send(Command::ListDirectories {
            token: 6,
            path: format!("{dir_arg}/doc"),
        })
        .await
        .unwrap();
    let event = event_rx.recv().await.expect("event");
    let Event::DirectoryCandidates { token, items } = event else {
        panic!("expected DirectoryCandidates, got {event:?}");
    };
    assert_eq!(token, 6);
    assert_eq!(
        items,
        vec![format!("{dir_arg}/docs"), format!("{dir_arg}/docs-old")]
    );

    drop(cmd_tx);
    let _ = handle.await;
}

#[cfg(unix)]
#[tokio::test]
async fn clipboard_attach_stages_an_image_or_reports_the_reason() {
    use std::os::unix::fs::PermissionsExt;

    fn reader(dir: &std::path::Path, body: &str) -> String {
        let path = dir.join("fake-clipboard.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    let dir = tempfile::tempdir().unwrap();
    // A real 1x1 PNG the reader prints to its stdout.
    let png = dir.path().join("shot.png");
    {
        let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([10, 20, 30, 255]));
        image.save(&png).unwrap();
    }
    let program = reader(dir.path(), &format!("cat '{}'", png.display()));
    let mut config = empty_config();
    config.attachments.clipboard_command = Some(program);

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let handle = tokio::spawn(run(
        config,
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    // A reader that prints an image: a staged, pre-probed attachment.
    cmd_tx.send(Command::AttachClipboard).await.unwrap();
    let event = event_rx.recv().await.expect("event");
    let Event::ClipboardImage { attachment } = event else {
        panic!("expected ClipboardImage, got {event:?}");
    };
    assert_eq!(
        attachment.probe.kind,
        Some(shuvarie_llm::AttachmentKind::Image)
    );
    assert!(attachment.probe.error.is_none());
    let staged = std::fs::read(&attachment.path).expect("the staged file exists");
    assert!(
        staged.starts_with(b"\x89PNG\r\n\x1a\n"),
        "the bytes are a PNG"
    );
    let _ = std::fs::remove_file(&attachment.path);

    // A reader that prints nothing: the reason rides the notice channel.
    let mut config = empty_config();
    config.attachments.clipboard_command = Some(reader(dir.path(), "exit 0"));
    let (cmd_tx2, cmd_rx2) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx2, mut event_rx2) = tokio::sync::mpsc::channel::<Event>(8);
    let handle2 = tokio::spawn(run(
        config,
        empty_connections(),
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx2,
        event_tx2,
    ));
    recv_skills_loaded(&mut event_rx2).await;
    cmd_tx2.send(Command::AttachClipboard).await.unwrap();
    let event = event_rx2.recv().await.expect("event");
    let Event::AttachmentNotice { text } = event else {
        panic!("expected AttachmentNotice, got {event:?}");
    };
    assert!(text.contains("no image"), "{text}");

    drop(cmd_tx);
    drop(cmd_tx2);
    let _ = handle.await;
    let _ = handle2.await;
}

/// A chat-completions mock whose first connection drops mid-turn: it streams a
/// text delta carrying `partial`, then the wire's in-band error envelope (a
/// 200-status terminal failure). Every later connection answers normally with
/// `reply`. All request bodies are recorded in order, so a test can assert what
/// a retried request carried.
fn spawn_flaky_openai(
    partial: &'static str,
    reply: &'static str,
    bodies: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut dropped = false;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            use std::io::{Read, Write};
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            while header_end.is_none() {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
                header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
            }
            if let Some(end) = header_end {
                let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.trim() == "content-length" {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while buf.len() < end + length {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                }
                bodies
                    .lock()
                    .expect("request sink poisoned")
                    .push(String::from_utf8_lossy(&buf[end..]).into_owned());
            }
            let body = String::from_utf8_lossy(&buf).into_owned();
            // Only chat completions are scripted; the session's background
            // embedding call (no `messages`) gets a plain (ignored) reply.
            let chat = body.contains("\"messages\"");
            let (content_type, sse) = if !chat {
                ("application/json", "{}".to_string())
            } else if !dropped {
                // The interrupted turn: part of a reply, then the wire's
                // in-band error envelope — a 200-status mid-stream failure.
                dropped = true;
                (
                    "text/event-stream",
                    format!(
                        "data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{partial}\"}}}}]}}\n\n\
                         data: {{\"error\":\"the connection dropped\"}}\n\n"
                    ),
                )
            } else {
                // The retry: a normal completion.
                (
                    "text/event-stream",
                    format!(
                        "data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{reply}\"}}}}]}}\n\n\
                         data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
                         data: [DONE]\n\n"
                    ),
                )
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    addr
}

/// A mid-turn connection failure must not make the retried request replay the
/// turn from its prompt. For a session whose turn is its first prompt — the
/// common single-task session — that re-sent the bare task with no history at
/// all, so the model read it as a fresh request and started the whole task
/// over. The retry instead re-sends the turn's own path, the interrupted reply
/// as its last message, so the request looks exactly like the conversation the
/// model was writing and the turn finishes.
#[tokio::test]
async fn a_retried_turn_carries_the_interrupted_reply() {
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let addr = spawn_flaky_openai(
        "HALFWAY-THROUGH-THE-TASK",
        "the finished reply",
        bodies.clone(),
    );

    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        empty_config(),
        connections,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "carry out the task".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    // The first attempt drops mid-stream; the retry waits out its backoff and
    // then finishes the turn.
    let mut saw_retry = false;
    let mut finished = false;
    let mut done_text = String::new();
    let mut reloaded_pane = false;
    let mut seen: Vec<String> = Vec::new();
    for _ in 0..64 {
        match tokio::time::timeout(std::time::Duration::from_secs(30), event_rx.recv()).await {
            Ok(Some(Event::RetryScheduled { .. })) => {
                seen.push("RetryScheduled".into());
                saw_retry = true;
            }
            Ok(Some(Event::Forked { .. })) => {
                seen.push("Forked".into());
                reloaded_pane = true;
            }
            Ok(Some(Event::StreamDone { text, .. })) => {
                seen.push("StreamDone".into());
                done_text = text;
                finished = true;
                break;
            }
            Ok(Some(other)) => seen.push(format!("{other:?}")),
            Ok(None) => {
                seen.push("<closed>".into());
                break;
            }
            Err(_) => {
                seen.push("<timeout>".into());
                break;
            }
        }
    }
    {
        let bodies = bodies.lock().expect("request sink poisoned");
        let chats: Vec<&str> = bodies
            .iter()
            .map(String::as_str)
            .filter(|body| body.contains("\"messages\""))
            .collect();
        assert!(
            saw_retry,
            "the failed attempt must schedule a turn retry: {seen:?} chat requests: {chats:?}"
        );
        assert!(finished, "the retried attempt must finish the turn");
        assert!(
            !reloaded_pane,
            "a retry must keep the pane's in-flight turn (no session reload): {seen:?}"
        );
        assert_eq!(
            done_text, "HALFWAY-THROUGH-THE-TASKthe finished reply",
            "the retry finishes the interrupted reply as one uninterrupted-looking reply: the \
             partial is re-sent as an assistant prefill, so the continuation is byte-continuous \
             and nothing (no cue, no separator) is inserted between the two halves"
        );
        assert_eq!(
            chats.len(),
            2,
            "the interrupted attempt and its retry: {chats:?}"
        );
        assert!(
            !chats[0].contains("HALFWAY-THROUGH-THE-TASK"),
            "the interrupted attempt could not have known its own reply: {}",
            chats[0]
        );
        assert!(
            chats[1].contains("carry out the task"),
            "the retried request still carries the turn's prompt: {}",
            chats[1]
        );
        assert!(
            chats[1].contains("HALFWAY-THROUGH-THE-TASK"),
            "the retried request must carry the interrupted reply instead of replaying \
             the turn from its prompt: {}",
            chats[1]
        );
        // The retried request is the conversation itself: it ends on the model's
        // own partial reply, re-sent as an assistant prefill, so the model just
        // carries on writing it.
        let retried_body: serde_json::Value =
            serde_json::from_str(chats[1]).expect("the retried request is JSON");
        let messages = retried_body["messages"]
            .as_array()
            .expect("the request carries messages");
        let last = messages.last().expect("the request carries the turn");
        assert_eq!(
            last["role"], "assistant",
            "the request ends on the model's own turn"
        );
        assert_eq!(last["content"], "HALFWAY-THROUGH-THE-TASK");
        // Nothing in the retried request may tell the model that anything went
        // wrong: the resume appends no cue and no repeated prompt.
        let retried = chats[1].to_lowercase();
        for cue in [
            "cut off",
            "connection failure",
            "connection reset",
            "previous attempt",
            "continue from",
        ] {
            assert!(
                !retried.contains(cue),
                "the retried request must not mention the interruption (`{cue}`): {}",
                chats[1]
            );
        }
    }

    drop(cmd_tx);
    let _ = handle.await;
}

/// The retry budget bounds back-to-back failures, not everything one turn runs
/// into: an attempt that got going — here it streams a delta before the wire
/// drops — ends the chain its predecessors were on, so the failure that cuts it
/// starts a fresh budget. The turn therefore completes even though the config
/// allows a single retry and its first two attempts both died; counting the
/// chain as a whole instead would have spent the only retry on the second
/// attempt and surfaced a `StreamError`.
#[tokio::test]
async fn an_attempt_that_got_going_restarts_the_retry_chain() {
    let (addr, chats) = spawn_scripted_openai(vec![
        // Attempt one: cut before it produced anything at all.
        "data: {\"error\":\"the connection dropped\"}\n\n",
        // Attempt two: it gets going (a delta lands), then drops too.
        "data: {\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"half \"}}]}\n\n\
         data: {\"error\":\"the connection dropped again\"}\n\n",
        // Attempt three: the turn finishes.
        "data: {\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"the end\"}}]}\n\n\
         data: {\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
         data: [DONE]\n\n",
    ]);

    // One retry allowed: only a chain that restarts after an attempt made
    // progress gets to the third request.
    let mut config = empty_config();
    config.retry.max_retries = 1;
    let (cmd_tx, mut event_rx, handle) = core_with_mock_config(
        addr,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
        config,
    )
    .await;
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "carry out the task".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();

    let mut attempts: Vec<(usize, usize)> = Vec::new();
    let mut done_text = None;
    for _ in 0..32 {
        match tokio::time::timeout(std::time::Duration::from_secs(30), event_rx.recv()).await {
            Ok(Some(Event::RetryScheduled {
                attempt,
                max_attempts,
                ..
            })) => attempts.push((attempt, max_attempts)),
            Ok(Some(Event::StreamDone { text, .. })) => {
                done_text = Some(text);
                break;
            }
            Ok(Some(Event::StreamError { error })) => {
                panic!("the budget must not run out while the turn keeps making progress: {error}")
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    assert_eq!(
        attempts,
        vec![(1, 1), (1, 1)],
        "the attempt that got going restarts the chain at 1"
    );
    let text = done_text.expect("the third attempt finishes the turn");
    assert!(
        text.contains("the end"),
        "the retried attempt finishes the interrupted reply: {text}"
    );
    assert_eq!(
        chats.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "two attempts cut by the wire and the one that finished"
    );

    drop(cmd_tx);
    let _ = handle.await;
}

/// Read one HTTP request off `stream`: the head, then the body its
/// `Content-Length` announces. `None` when the peer went away before the head
/// arrived.
fn read_http_request(stream: &mut std::net::TcpStream) -> Option<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    while header_end.is_none() {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
        header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    }
    let end = header_end?;
    let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim() == "content-length" {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < end + length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    Some(String::from_utf8_lossy(&buf[end..]).into_owned())
}

/// Write a one-delta `text/event-stream` reply carrying `content`.
fn write_sse_reply(stream: &mut std::net::TcpStream, content: &str) {
    use std::io::Write;
    let sse = format!(
        "data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}}}}]}}\n\n\
         data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
         data: [DONE]\n\n"
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

/// An OpenAI-compatible mock that scripts its chat replies: the *n*-th chat
/// request is answered with the *n*-th body of `script`, written verbatim as a
/// `text/event-stream` (the last body repeats for every later request, so a
/// test can script a failure and then the recovery). Non-chat requests — the
/// session's background embedding call — get an empty JSON reply. The returned
/// counter says how many chat requests were answered.
fn spawn_scripted_openai(
    script: Vec<&'static str>,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    assert!(
        !script.is_empty(),
        "a scripted mock needs a reply to start on"
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let chats = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = chats.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let counter = counter.clone();
            // Cheap to clone (a handful of `&'static str`) and cheaper than
            // sharing the script behind a lock the reply threads would contend
            // on.
            let script = script.clone();
            std::thread::spawn(move || {
                let Some(body) = read_http_request(&mut stream) else {
                    return;
                };
                if !body.contains("\"messages\"") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                    return;
                }
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let sse = script[n.min(script.len() - 1)];
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    (addr, chats)
}

/// A recording OpenAI-compatible mock, one thread per connection. Chat
/// requests are answered with `reply-<n>` (`n` counting them), so a test can
/// tell which turn's reply a later request carries; when `hang_first` is set
/// the first chat request streams it as its only delta and then holds the
/// connection open, leaving the turn in flight for the test to cancel.
/// Non-chat requests — the session's background embedding call — get an empty
/// JSON reply.
fn spawn_recording_openai(
    hang_first: Option<&'static str>,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = std::sync::Arc::new(AtomicUsize::new(0));
    let sink = bodies.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let bodies = sink.clone();
            let counter = counter.clone();
            std::thread::spawn(move || {
                let Some(body) = read_http_request(&mut stream) else {
                    return;
                };
                let chat = body.contains("\"messages\"");
                bodies.lock().expect("request sink poisoned").push(body);
                if !chat {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                    return;
                }
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1
                    && let Some(partial) = hang_first
                {
                    // The interrupted turn: a partial delta and no reply end.
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
                    );
                    let chunk = format!(
                        "data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{partial}\"}}}}]}}\n\n"
                    );
                    let _ = stream.write_all(chunk.as_bytes());
                    let _ = stream.flush();
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    return;
                }
                write_sse_reply(&mut stream, &format!("reply-{n}"));
            });
        }
    });
    (addr, bodies)
}

/// The chat request bodies the mock recorded, in order.
fn recorded_chats(bodies: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
    bodies
        .lock()
        .expect("request sink poisoned")
        .iter()
        .filter(|body| body.contains("\"messages\""))
        .cloned()
        .collect()
}

/// The core running against `addr` as its active `openai-compat` provider, on
/// a fresh in-memory store and with no startup session.
async fn core_with_mock(
    addr: std::net::SocketAddr,
) -> (
    tokio::sync::mpsc::Sender<Command>,
    tokio::sync::mpsc::Receiver<Event>,
    tokio::task::JoinHandle<()>,
) {
    core_with_mock_store(
        addr,
        Store::open_in_memory().await.unwrap(),
        StartupSession::None,
    )
    .await
}

/// The core running against `addr` on `store`, opening `startup`. The caller
/// keeps its own handle on the store, so it can seed the sessions the core
/// starts from or inspect the rows it wrote — the handle is shared, so a second
/// core over the same store is a restart over the same database.
async fn core_with_mock_store(
    addr: std::net::SocketAddr,
    store: Store,
    startup: StartupSession,
) -> (
    tokio::sync::mpsc::Sender<Command>,
    tokio::sync::mpsc::Receiver<Event>,
    tokio::task::JoinHandle<()>,
) {
    core_with_mock_config(addr, store, startup, empty_config()).await
}

/// [`core_with_mock_store`] with a config the test tunes — the retry budget,
/// so a backoff chain is short enough to wait out.
async fn core_with_mock_config(
    addr: std::net::SocketAddr,
    store: Store,
    startup: StartupSession,
    config: Config,
) -> (
    tokio::sync::mpsc::Sender<Command>,
    tokio::sync::mpsc::Receiver<Event>,
    tokio::task::JoinHandle<()>,
) {
    let mut connections = empty_connections();
    connections.providers.insert(
        "mock".into(),
        ProviderConfig::new(
            "mock",
            "openai-compat",
            Some("sk-test".into()),
            Some(format!("http://{addr}/v1")),
        ),
    );
    connections.active = Some(Active {
        provider: "mock".into(),
        model: Some("test-model".into()),
        variant: None,
        subagent_model: None,
    });
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let handle = tokio::spawn(run(
        config,
        connections,
        store,
        startup,
        None,
        None,
        permissions_for_tests(),
        TrustGrants::all(),
        Default::default(),
        cmd_rx,
        event_tx,
    ));
    (cmd_tx, event_rx, handle)
}

/// Drain events until the session loads, returning the loaded snapshot: the
/// startup load and `Command::LoadSession` both answer with exactly this.
async fn recv_session_loaded(event_rx: &mut tokio::sync::mpsc::Receiver<Event>) -> Session {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for SessionLoaded")
            .expect("core task ended");
        match ev {
            Event::SessionLoaded { session, .. } => return session,
            Event::SessionError { error } => panic!("the session failed to load: {error}"),
            _ => {}
        }
    }
}

/// Run one compaction pass and wait for its `SessionCompacted`.
async fn compact_and_wait(
    cmd_tx: &tokio::sync::mpsc::Sender<Command>,
    event_rx: &mut tokio::sync::mpsc::Receiver<Event>,
) {
    cmd_tx
        .send(Command::CompactSession { instruction: None })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for SessionCompacted")
            .expect("core task ended");
        match ev {
            Event::SessionCompacted { .. } => return,
            Event::SessionError { error } => panic!("compaction errored: {error}"),
            _ => {}
        }
    }
}

/// Send one user prompt and wait out its turn.
async fn send_and_drain(
    cmd_tx: &tokio::sync::mpsc::Sender<Command>,
    event_rx: &mut tokio::sync::mpsc::Receiver<Event>,
    prompt: &str,
) {
    cmd_tx
        .send(Command::SendMessage {
            content: prompt.into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    drain_until_stream_done(event_rx).await;
}

/// A new user prompt's request is built from the active path, so every earlier
/// turn's assistant reply rides the history — the reply immediately before the
/// pending prompt included, which is neither replayed as the request's prompt
/// nor left out of it.
#[tokio::test]
async fn a_new_prompt_carries_the_previous_turns_replies() {
    let (addr, bodies) = spawn_recording_openai(None);
    let (cmd_tx, mut event_rx, handle) = core_with_mock(addr).await;
    recv_skills_loaded(&mut event_rx).await;

    send_and_drain(&cmd_tx, &mut event_rx, "first task").await;
    send_and_drain(&cmd_tx, &mut event_rx, "second task").await;
    drop(cmd_tx);
    let _ = handle.await;

    let chats = recorded_chats(&bodies);
    assert_eq!(chats.len(), 2, "the session's two turns: {chats:?}");
    assert!(
        chats[0].contains("first task") && !chats[0].contains("reply-1"),
        "the first turn could not have known its own reply: {}",
        chats[0]
    );
    assert!(
        chats[1].contains("first task"),
        "the first prompt stays in the next request's history: {}",
        chats[1]
    );
    assert!(
        chats[1].contains("reply-1"),
        "the first turn's assistant reply rides the next request instead of being \
         left out: {}",
        chats[1]
    );
    assert!(
        chats[1].contains("second task"),
        "the pending prompt is the request's own prompt: {}",
        chats[1]
    );
}

/// Compaction is the one thing that may leave earlier assistant replies out of
/// a later prompt's request: the summary replaces the head it covers, while the
/// kept tail — assistant replies included — still rides along.
#[tokio::test]
async fn a_new_prompt_after_a_compaction_keeps_the_tail_replies() {
    let (addr, bodies) = spawn_recording_openai(None);
    let (cmd_tx, mut event_rx, handle) = core_with_mock(addr).await;
    recv_skills_loaded(&mut event_rx).await;

    for prompt in ["first task", "second task", "third task"] {
        send_and_drain(&cmd_tx, &mut event_rx, prompt).await;
    }
    // The compacted history: six messages, so the plan keeps the last four and
    // summarizes the first turn. The summarizer is the mock's fourth chat
    // request, so its reply becomes the summary text.
    cmd_tx
        .send(Command::CompactSession { instruction: None })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for SessionCompacted")
            .expect("core task ended");
        match ev {
            Event::SessionCompacted { .. } => break,
            Event::SessionError { error } => panic!("compaction errored: {error}"),
            _ => {}
        }
    }
    send_and_drain(&cmd_tx, &mut event_rx, "fourth task").await;
    drop(cmd_tx);
    let _ = handle.await;

    let chats = recorded_chats(&bodies);
    assert_eq!(
        chats.len(),
        5,
        "three turns, the summarizer, and the new turn: {chats:?}"
    );
    let request = &chats[4];
    assert!(
        request.contains("reply-4"),
        "the summary replaces the history it covers: {request}"
    );
    for compacted in ["first task", "reply-1"] {
        assert!(
            !request.contains(compacted),
            "the summarized {compacted:?} is compacted away: {request}"
        );
    }
    for kept in [
        "second task",
        "reply-2",
        "third task",
        "reply-3",
        "fourth task",
    ] {
        assert!(
            request.contains(kept),
            "the kept tail's {kept:?} rides the new prompt's request: {request}"
        );
    }
}

/// Cancelling a turn must not leave the assistant's partial reply out of the
/// conversation: the next prompt's request carries it above the prompt, so the
/// model continues from what the interrupted turn had already produced.
#[tokio::test]
async fn a_new_prompt_after_an_interrupted_turn_keeps_the_partial_reply() {
    let (addr, bodies) = spawn_recording_openai(Some("HALFWAY-THROUGH-THE-TASK"));
    let (cmd_tx, mut event_rx, handle) = core_with_mock(addr).await;
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SendMessage {
            content: "first task".into(),
            attachments: Vec::new(),
            model: None,
        })
        .await
        .unwrap();
    // The turn streams its partial reply and then holds: interrupt it once the
    // partial is in.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for the partial reply")
            .expect("core task ended");
        match ev {
            Event::TokenReceived { content } => {
                assert_eq!(content, "HALFWAY-THROUGH-THE-TASK");
                break;
            }
            Event::StreamError { error } => panic!("the turn errored: {error}"),
            _ => {}
        }
    }
    cmd_tx.send(Command::CancelStream).await.unwrap();
    send_and_drain(&cmd_tx, &mut event_rx, "second task").await;
    drop(cmd_tx);
    let _ = handle.await;

    let chats = recorded_chats(&bodies);
    assert_eq!(
        chats.len(),
        2,
        "the interrupted turn and the next: {chats:?}"
    );
    assert!(
        chats[1].contains("first task") && chats[1].contains("HALFWAY-THROUGH-THE-TASK"),
        "the interrupted turn's prompt and partial reply stay in the next request's \
         history: {}",
        chats[1]
    );
    assert!(
        chats[1].contains("second task"),
        "the pending prompt is the request's own prompt: {}",
        chats[1]
    );
}

/// A session the core did not build in this process — an app restart resuming
/// the most recent session — is rebuilt from its stored rows, so the next
/// prompt's request still carries every earlier turn's replies. The reload is
/// the one place a reply could fall out of the active path without any turn
/// having been compacted, cancelled or redone.
#[tokio::test]
async fn a_new_prompt_after_a_restart_carries_the_loaded_sessions_replies() {
    let (addr, bodies) = spawn_recording_openai(None);
    let store = Store::open_in_memory().await.unwrap();

    let (cmd_tx, mut event_rx, handle) =
        core_with_mock_store(addr, store.clone(), StartupSession::None).await;
    recv_skills_loaded(&mut event_rx).await;
    send_and_drain(&cmd_tx, &mut event_rx, "first task").await;
    send_and_drain(&cmd_tx, &mut event_rx, "second task").await;
    drop(cmd_tx);
    let _ = handle.await;

    // Restart over the same store: the core loads the session back from its
    // rows before the third prompt is sent.
    let (cmd_tx, mut event_rx, handle) =
        core_with_mock_store(addr, store.clone(), StartupSession::MostRecent).await;
    recv_skills_loaded(&mut event_rx).await;
    let loaded = recv_session_loaded(&mut event_rx).await;
    assert_eq!(
        loaded
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        vec!["first task", "reply-1", "second task", "reply-2"],
        "the reload rebuilds the active path, the replies included"
    );
    send_and_drain(&cmd_tx, &mut event_rx, "third task").await;
    drop(cmd_tx);
    let _ = handle.await;

    let chats = recorded_chats(&bodies);
    assert_eq!(
        chats.len(),
        3,
        "the first run's two turns and the restarted core's one: {chats:?}"
    );
    let request = &chats[2];
    for carried in [
        "first task",
        "reply-1",
        "second task",
        "reply-2",
        "third task",
    ] {
        assert!(
            request.contains(carried),
            "the loaded session's {carried:?} rides the new prompt's request: {request}"
        );
    }
}

/// A follow-up prompt's request carries the earlier turn's tool activity: the
/// calls it made and the results answering them ride the history, so the model
/// keeps the work that produced them instead of the turn's text alone.
#[tokio::test]
async fn a_new_prompt_replays_the_previous_turns_tool_activity() {
    let (addr, bodies) = spawn_recording_openai(None);
    let store = Store::open_in_memory().await.unwrap();

    // A session as a restart finds it: one turn that read a file and reported
    // what it found.
    let mut seed = store.clone();
    let session_id = seed
        .create_session("t", Some("mock"), Some("test-model"), None)
        .await
        .unwrap();
    let prompt = seed
        .append_message(session_id, None, shuvarie_llm::Role::User, "read the file")
        .await
        .unwrap();
    let assistant = seed
        .append_assistant_message(
            session_id,
            Some(prompt.id),
            "reading it",
            &[],
            &[shuvarie_db::TextSegment {
                after_tool: 0,
                text: "reading it".into(),
            }],
            false,
            shuvarie_llm::TokenUsage::default(),
            0.0,
            &shuvarie_llm::TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    seed.append_tool_call(
        session_id,
        assistant.id,
        0,
        "read_file",
        r#"{"path":"src/main.rs"}"#,
        "REPLAYED-TOOL-OUTPUT",
        "",
        true,
        false,
        None,
        "",
        None,
        None,
        0,
        "",
    )
    .await
    .unwrap();
    seed.set_active_leaf(session_id, Some(assistant.id))
        .await
        .unwrap();

    let (cmd_tx, mut event_rx, handle) =
        core_with_mock_store(addr, store.clone(), StartupSession::MostRecent).await;
    recv_skills_loaded(&mut event_rx).await;
    let loaded = recv_session_loaded(&mut event_rx).await;
    assert_eq!(
        loaded.tool_records.len(),
        1,
        "the reload keeps the turn's tool record"
    );

    send_and_drain(&cmd_tx, &mut event_rx, "and the rest?").await;
    drop(cmd_tx);
    let _ = handle.await;

    let chats = recorded_chats(&bodies);
    assert_eq!(chats.len(), 1, "the new prompt's turn: {chats:?}");
    let request = &chats[0];
    assert!(
        request.contains(
            r#"{"role":"assistant","content":"reading it","tool_calls":[{"type":"function","id":"call_1_0","function":{"name":"read_file","arguments":"{\"path\":\"src/main.rs\"}"}}]}"#
        ),
        "the earlier turn's call rides the request: {request}"
    );
    assert!(
        request.contains(
            r#"{"role":"tool","tool_call_id":"call_1_0","content":"REPLAYED-TOOL-OUTPUT"}"#
        ),
        "the result answering it rides the request too: {request}"
    );
    assert!(
        request.contains("tool_calls") && request.contains("read_file"),
        "the earlier turn's call rides the request: {request}"
    );
    assert!(
        request.contains("REPLAYED-TOOL-OUTPUT"),
        "the result answering it rides the request too: {request}"
    );
    for carried in ["read the file", "and the rest?"] {
        assert!(
            request.contains(carried),
            "the session's {carried:?} still rides the request: {request}"
        );
    }
}

/// Switching to a stored session reloads its path; the next prompt's request is
/// the loaded session's history — its earlier replies included — and not the
/// session that was active a moment ago.
#[tokio::test]
async fn a_new_prompt_after_switching_to_a_stored_session_carries_its_replies() {
    let (addr, bodies) = spawn_recording_openai(None);
    let store = Store::open_in_memory().await.unwrap();
    let (cmd_tx, mut event_rx, handle) =
        core_with_mock_store(addr, store.clone(), StartupSession::None).await;
    recv_skills_loaded(&mut event_rx).await;

    send_and_drain(&cmd_tx, &mut event_rx, "first task").await;
    send_and_drain(&cmd_tx, &mut event_rx, "second task").await;
    let mut probe = store.clone();
    let first = probe
        .most_recent_session()
        .await
        .unwrap()
        .expect("the first session's row")
        .id;

    // A second session, so the switch has something to load away from.
    cmd_tx.send(Command::NewSession).await.unwrap();
    send_and_drain(&cmd_tx, &mut event_rx, "other task").await;

    cmd_tx
        .send(Command::LoadSession { id: first })
        .await
        .unwrap();
    let loaded = recv_session_loaded(&mut event_rx).await;
    assert_eq!(loaded.id, Some(first));
    assert_eq!(
        loaded
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        vec!["first task", "reply-1", "second task", "reply-2"],
        "the switch loads the stored session's path, the replies included"
    );

    send_and_drain(&cmd_tx, &mut event_rx, "third task").await;
    drop(cmd_tx);
    let _ = handle.await;

    let chats = recorded_chats(&bodies);
    assert_eq!(
        chats.len(),
        4,
        "two turns, the other session's turn, and the switched turn: {chats:?}"
    );
    let request = &chats[3];
    for carried in [
        "first task",
        "reply-1",
        "second task",
        "reply-2",
        "third task",
    ] {
        assert!(
            request.contains(carried),
            "the loaded session's {carried:?} rides the new prompt's request: {request}"
        );
    }
    for other in ["other task", "reply-3"] {
        assert!(
            !request.contains(other),
            "the left session's {other:?} stays out of the loaded one's request: {request}"
        );
    }
}

/// Compaction has to survive the store round-trip: the reloaded path rebuilds
/// the summary marker, so a prompt sent after a restart still sends
/// `[summary, kept tail]` — the summarized head stays away, the kept tail's
/// replies ride along. A reload that lost the marker would quietly re-send the
/// whole compacted head on the next request.
#[tokio::test]
async fn a_new_prompt_after_a_restart_on_a_compacted_session_keeps_the_tail() {
    let (addr, bodies) = spawn_recording_openai(None);
    let store = Store::open_in_memory().await.unwrap();

    let (cmd_tx, mut event_rx, handle) =
        core_with_mock_store(addr, store.clone(), StartupSession::None).await;
    recv_skills_loaded(&mut event_rx).await;
    for prompt in ["first task", "second task", "third task"] {
        send_and_drain(&cmd_tx, &mut event_rx, prompt).await;
    }
    compact_and_wait(&cmd_tx, &mut event_rx).await;
    drop(cmd_tx);
    let _ = handle.await;

    let (cmd_tx, mut event_rx, handle) =
        core_with_mock_store(addr, store.clone(), StartupSession::MostRecent).await;
    recv_skills_loaded(&mut event_rx).await;
    let loaded = recv_session_loaded(&mut event_rx).await;
    assert!(
        loaded.checkpoint.is_some(),
        "the reload carries the checkpoint, or the compacted head would be sent again"
    );
    send_and_drain(&cmd_tx, &mut event_rx, "fourth task").await;
    drop(cmd_tx);
    let _ = handle.await;

    let chats = recorded_chats(&bodies);
    assert_eq!(
        chats.len(),
        5,
        "three turns, the summarizer, and the restarted core's turn: {chats:?}"
    );
    // The summarizer is the fourth chat request, so its reply is the summary
    // text that stands in for the compacted head.
    let request = &chats[4];
    for compacted in ["first task", "reply-1"] {
        assert!(
            !request.contains(compacted),
            "the summarized {compacted:?} stays compacted away across the restart: {request}"
        );
    }
    for kept in [
        "reply-4",
        "second task",
        "reply-2",
        "third task",
        "reply-3",
        "fourth task",
    ] {
        assert!(
            request.contains(kept),
            "the summary and the kept tail's {kept:?} ride the new prompt's request: {request}"
        );
    }
}

/// History search debounces a typing burst into the one query the user
/// stopped on, and a partial word matches through the FTS index.
#[tokio::test]
async fn history_search_debounces_a_typing_burst_and_matches_prefixes() {
    let (addr, _bodies) = spawn_recording_openai(None);
    let store = Store::open_in_memory().await.unwrap();
    let mut writer = store.clone();
    let id = writer.create_session("t", None, None, None).await.unwrap();
    writer
        .append_message(
            id,
            None,
            shuvarie_llm::Role::User,
            "debouncing search input",
        )
        .await
        .unwrap();

    let (cmd_tx, mut event_rx, handle) =
        core_with_mock_store(addr, store.clone(), StartupSession::None).await;
    recv_skills_loaded(&mut event_rx).await;

    for query in ["d", "de", "deb", "debounc"] {
        cmd_tx
            .send(Command::SearchHistory {
                query: query.into(),
            })
            .await
            .unwrap();
    }

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut results = Vec::new();
    while results.is_empty() {
        let ev = tokio::time::timeout(deadline - tokio::time::Instant::now(), event_rx.recv())
            .await
            .expect("timed out waiting for SearchResults")
            .expect("core task ended");
        if let Event::SearchResults { hits } = ev {
            results.push(hits);
        }
    }
    assert_eq!(
        results.len(),
        1,
        "the four keystroke queries coalesce into one search"
    );
    let hits = &results[0];
    assert_eq!(hits.len(), 1, "the prefix finds the message: {hits:?}");
    assert_eq!(hits[0].content, "debouncing search input");
    assert!(hits[0].score > 0.0, "ranked by the FTS index");

    // Nothing else arrives for the superseded queries.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(400);
    loop {
        let Ok(Some(ev)) = tokio::time::timeout_at(deadline, event_rx.recv()).await else {
            break;
        };
        if let Event::SearchResults { hits } = ev {
            panic!("a superseded query also answered: {hits:?}");
        }
    }

    drop(cmd_tx);
    let _ = handle.await;
}

/// A scripted OpenAI-compatible mock that also records every chat request body
/// it served: the *n*-th chat request gets the *n*-th script entry (the last
/// one repeats), and non-chat requests (the embedding call) get `{}`.
fn spawn_scripted_recording_openai(
    script: Vec<String>,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    assert!(
        !script.is_empty(),
        "a scripted mock needs a reply to start on"
    );
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = std::sync::Arc::new(AtomicUsize::new(0));
    let sink = bodies.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let counter = counter.clone();
            let sink = sink.clone();
            let script = script.clone();
            std::thread::spawn(move || {
                let Some(body) = read_http_request(&mut stream) else {
                    return;
                };
                let chat = body.contains("\"messages\"");
                sink.lock().expect("request sink poisoned").push(body);
                if !chat {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                    return;
                }
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let sse = &script[n.min(script.len() - 1)];
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    (addr, bodies)
}

/// A one-delta text reply as an SSE body.
fn sse_text(content: &str) -> String {
    format!(
        "data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{content}\"}}}}]}}\n\n\
         data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
         data: [DONE]\n\n"
    )
}

/// A tool-call reply calling `name` with `arguments` (raw JSON), as an SSE body.
fn sse_tool_call(call_id: &str, name: &str, arguments: &str) -> String {
    let arguments = serde_json::to_string(arguments).expect("json string");
    format!(
        "data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{arguments}}}}}]}}}}]}}\n\n\
         data: {{\"object\":\"chat.completion.chunk\",\"id\":\"c\",\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
         data: [DONE]\n\n"
    )
}

/// Goal mode end to end: `/goal` runs the objective with the goal-mode
/// preamble and the `goal` tool offered, the stop hook blocks the end of a
/// turn that leaves the goal open and starts a continuation carrying the
/// reminder, and the agent's `goal { op: complete }` call ends the work — no
/// further turn follows.
#[tokio::test]
async fn goal_mode_continues_until_the_goal_tool_completes_it() {
    let first_turn = sse_text("working on it");
    let completes_goal = sse_tool_call(
        "call_goal",
        "goal",
        r#"{"op":"complete","summary":"cargo test passes"}"#,
    );
    let final_reply = sse_text("all done");
    let script = vec![first_turn, completes_goal, final_reply];
    let (addr, bodies) = spawn_scripted_recording_openai(script);
    let (cmd_tx, mut event_rx, handle) = core_with_mock(addr).await;
    recv_skills_loaded(&mut event_rx).await;

    cmd_tx
        .send(Command::SetGoal {
            objective: "  Make the build green  ".into(),
        })
        .await
        .unwrap();

    // Collect events until the second turn's reply is done: the first turn's
    // StreamDone, the stop hook's GoalChanged, the reminder prompt, the goal
    // tool's GoalChanged, and the final StreamDone.
    let mut goals_events: Vec<Vec<shuvarie_core::Goal>> = Vec::new();
    let mut turn_prompts: Vec<String> = Vec::new();
    let mut goal_tool_output = None;
    let mut stream_dones = 0;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    while stream_dones < 2 {
        let ev = tokio::time::timeout_at(deadline, event_rx.recv())
            .await
            .expect("timed out waiting for the goal turns")
            .expect("core task ended");
        match ev {
            Event::GoalChanged { goals } => goals_events.push(goals),
            Event::TurnStarted { content, .. } => turn_prompts.push(content),
            Event::ToolFinished { name, output, .. } if name == "goal" => {
                goal_tool_output = Some(output);
            }
            Event::StreamDone { .. } => stream_dones += 1,
            Event::StreamError { error } => panic!("unexpected stream error: {error}"),
            _ => {}
        }
    }

    // 1. Starting the goal broadcast it active, and the turn carried the goal
    //    prompt itself.
    assert_eq!(
        goals_events[0].len(),
        1,
        "the goal is broadcast when it starts: {goals_events:?}"
    );
    assert_eq!(goals_events[0][0].status, shuvarie_core::GoalStatus::Active);
    assert_eq!(goals_events[0][0].objective, "Make the build green");
    assert_eq!(
        turn_prompts[0], "/goal Make the build green",
        "the turn is the goal prompt as typed"
    );

    // 2. The stop hook continued the work: the continuation count rose and the
    //    second turn is the reminder naming the original goal.
    assert!(
        goals_events
            .iter()
            .any(|goals| goals.first().is_some_and(|goal| goal.continuations == 1)),
        "the stop hook recorded a continuation: {goals_events:?}"
    );
    assert_eq!(turn_prompts.len(), 2, "{turn_prompts:?}");
    assert!(
        turn_prompts[1].contains("goal check #1"),
        "the reminder turn follows the stop hook: {}",
        turn_prompts[1]
    );
    assert!(turn_prompts[1].contains("Make the build green"));

    // 3. The goal tool completed the goal and broadcast it; the next turn
    //    followed the tool result, and no further turn started after it.
    assert!(
        goals_events.iter().any(|goals| goals
            .first()
            .is_some_and(|goal| goal.status == shuvarie_core::GoalStatus::Completed)),
        "completing through the tool closes the goal: {goals_events:?}"
    );
    let output = goal_tool_output.expect("the goal tool finished with its result");
    assert!(output.contains("Goal completed."), "{output}");
    assert!(output.contains("cargo test passes"), "{output}");

    // A Ping afterwards proves the run loop is idle: no further continuation
    // turn starts once the goal is completed.
    cmd_tx.send(Command::Ping).await.unwrap();
    loop {
        let ev = tokio::time::timeout_at(deadline, event_rx.recv())
            .await
            .expect("timed out waiting for Pong")
            .expect("core task ended");
        match ev {
            Event::Pong => break,
            Event::TurnStarted { content, .. } => {
                panic!("no turn may start after the goal completed: {content}")
            }
            _ => {}
        }
    }

    let chats = recorded_chats(&bodies);
    assert_eq!(
        chats.len(),
        3,
        "one request per model call — first turn, goal tool call, final reply: {chats:?}"
    );
    assert!(
        chats[0].contains("goal mode") && chats[0].contains("\"name\":\"goal\""),
        "the goal-mode preamble note and the `goal` tool ride the first request: {}",
        chats[0]
    );
    assert!(
        chats[1].contains("goal check #1") && chats[1].contains("Make the build green"),
        "the continuation request carries the reminder: {}",
        chats[1]
    );
    assert!(
        chats[2].contains("Goal completed."),
        "the final request carries the goal tool's result: {}",
        chats[2]
    );

    drop(cmd_tx);
    let _ = handle.await;
}

/// The `active` block's `subagent-model`: when set, every spawn streams on
/// that model, while the main turn keeps its own; when unset, a spawn runs on
/// the main model.
#[tokio::test]
async fn subagent_runs_on_the_configured_subagent_model() {
    let spawns = |subagent_model: Option<&str>| {
        let subagent_model = subagent_model.map(str::to_string);
        async move {
            let script = vec![
                sse_tool_call(
                    "call_sub",
                    "subagent",
                    r#"{"title":"say hi","instruction":"Say hi and report back."}"#,
                ),
                sse_text("hi from the subagent"),
                sse_text("all done"),
            ];
            let (addr, bodies) = spawn_scripted_recording_openai(script);
            let mut connections = empty_connections();
            connections.providers.insert(
                "mock".into(),
                ProviderConfig::new(
                    "mock",
                    "openai-compat",
                    Some("sk-test".into()),
                    Some(format!("http://{addr}/v1")),
                ),
            );
            connections.active = Some(Active {
                provider: "mock".into(),
                model: Some("test-model".into()),
                variant: None,
                subagent_model,
            });
            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Command>(8);
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
            let handle = tokio::spawn(run(
                empty_config(),
                connections,
                Store::open_in_memory().await.unwrap(),
                StartupSession::None,
                None,
                None,
                permissions_for_tests(),
                TrustGrants::all(),
                Default::default(),
                cmd_rx,
                event_tx,
            ));
            recv_skills_loaded(&mut event_rx).await;
            cmd_tx
                .send(Command::SendMessage {
                    content: "delegate this".into(),
                    attachments: Vec::new(),
                    model: None,
                })
                .await
                .unwrap();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let ev = tokio::time::timeout_at(deadline, event_rx.recv())
                    .await
                    .expect("timed out waiting for the turn to finish")
                    .expect("core task ended");
                if let Event::StreamError { error } = ev {
                    panic!("unexpected stream error: {error}");
                }
                if matches!(ev, Event::StreamDone { .. }) {
                    break;
                }
            }
            let chats = recorded_chats(&bodies);
            drop(cmd_tx);
            let _ = handle.await;
            chats
        }
    };

    // With an override: the main turn, the spawn, and the main turn's
    // follow-up all go out — the middle one on the subagent's model.
    let chats = spawns(Some("fast-model")).await;
    assert_eq!(chats.len(), 3, "one request per model call: {chats:?}");
    let models: Vec<&str> = chats
        .iter()
        .map(|chat| {
            if chat.contains("\"model\":\"fast-model\"") {
                "fast-model"
            } else if chat.contains("\"model\":\"test-model\"") {
                "test-model"
            } else {
                panic!("request names neither model: {chat}");
            }
        })
        .collect();
    assert_eq!(
        models,
        vec!["test-model", "fast-model", "test-model"],
        "the spawn runs on `subagent-model`, the main turn keeps its own"
    );

    // Without the override: the spawn runs on the main model.
    let chats = spawns(None).await;
    assert_eq!(chats.len(), 3, "one request per model call: {chats:?}");
    assert!(
        chats
            .iter()
            .all(|chat| chat.contains("\"model\":\"test-model\"")),
        "with no `subagent-model` every request uses the main model: {chats:?}"
    );
}
