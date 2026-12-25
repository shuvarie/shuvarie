use crate::core_task::steer::SteerSignal;

use super::*;
use crate::tools::codemode::Mode;
use futures_util::StreamExt as _;
use selune::ProviderType;
use shuvarie_llm::ProviderKind;
use shuvarie_llm::StreamItem;
use shuvarie_llm::TokenUsage;

fn provider(id: &str, kind: &str) -> ProviderConfig {
    ProviderConfig::new(id, kind, Some("tok".into()), None)
}

/// Undo is a pointer write: the checkpoint row the session pointed at is
/// dropped, and the one it had replaced becomes the session's again. On the
/// first compaction there is nothing to restore, so the session falls back to
/// its whole transcript.
#[tokio::test]
async fn undoing_a_compaction_restores_the_previous_checkpoint() {
    use shuvarie_llm::Role;

    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store.create_session("t", None, None, None).await.unwrap();
    let u1 = store
        .append_message(sid, None, Role::User, "u1")
        .await
        .unwrap();
    let first = store
        .append_checkpoint(sid, "first checkpoint")
        .await
        .unwrap();
    store
        .set_checkpoint(sid, Some(first.id), Some(u1.id), None, None)
        .await
        .unwrap();

    let u2 = store
        .append_message(sid, Some(u1.id), Role::User, "u2")
        .await
        .unwrap();
    let second = store
        .append_checkpoint(sid, "second checkpoint")
        .await
        .unwrap();
    store
        .set_checkpoint(
            sid,
            Some(second.id),
            Some(u2.id),
            Some(first.id),
            Some(u1.id),
        )
        .await
        .unwrap();

    assert!(restore_compaction(&mut store, sid).await.unwrap());
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(stored.summary_id, Some(first.id), "the earlier one is back");
    assert_eq!(stored.summary_cut_id, Some(u1.id));
    assert_eq!(stored.prev_summary_id, None, "nothing before the first");
    assert!(
        stored.messages.iter().all(|m| m.id != second.id),
        "the undone row is gone rather than left behind"
    );
    assert!(
        stored.messages.iter().any(|m| m.id == first.id),
        "the restored checkpoint row survives"
    );

    assert!(restore_compaction(&mut store, sid).await.unwrap());
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(stored.summary_id, None, "the whole transcript comes back");
    assert!(
        !restore_compaction(&mut store, sid).await.unwrap(),
        "nothing left"
    );
}

/// `[context]` settings sized as a 128k-window model would have them: the value a
/// test names is the tail it asked to keep, and the window is what a catalog
/// entry for such a model reports. The spill is off, because a unit test has
/// nothing to keep.
fn test_limits(keep_recent_tokens: u64) -> crate::compaction::CompactionSettings {
    crate::compaction::CompactionSettings {
        limits: crate::compaction::CompactionLimits {
            keep_recent_tokens,
            window: 128_000,
        },
        transcripts: None,
    }
}

fn connections_with(providers: &[(&str, &str)]) -> Connections {
    let mut connections = Connections::default();
    for (id, kind) in providers {
        connections
            .providers
            .insert(id.to_string(), provider(id, kind));
    }
    connections
}

/// A synthetic catalog provider listing one model with a known context window.
fn catalog_provider_with_model(
    provider_id: &str,
    model_id: &str,
    context: u64,
) -> selune::Provider {
    serde_json::from_value(serde_json::json!({
        "name": "Test",
        "id": provider_id,
        "models": [{
            "id": model_id,
            "modelCode": format!("acme/{model_id}"),
            "name": "Test Model",
            "reasoning": false,
            "attachment": false,
            "limit": { "context": context },
            "cost": {}
        }]
    }))
    .expect("synthetic provider")
}

/// A model the catalog does not list is bounded by the configured fallback for
/// trimming, but its compaction trigger and compaction sizing stay off: a
/// guessed window smaller than the real model would stop a custom model for
/// compaction after only a few rounds.
#[test]
fn an_unknown_model_keeps_compaction_off_its_fallback_window() {
    let config = Config::default();
    let fallback = config.context.fallback_context_length;
    let provider = catalog_provider_with_model("acme", "known-model", 200_000);

    let budget = context_budget(&config, Some(&provider), "custom-model").expect("budget");
    assert_eq!(budget.window(), fallback, "trimming still has a bound");
    assert_eq!(
        budget.trigger_window(),
        0,
        "no guessed window triggers compaction"
    );

    let limits = compaction_settings(&config, Some(&provider), "custom-model");
    assert_eq!(
        limits.limits.window, 0,
        "compaction is not sized by a guess"
    );
    assert_eq!(
        limits.limits.keep_recent_tokens,
        shuvarie_llm::tail_budget(0, 0),
        "the unknown-window tail default applies"
    );
}

/// A catalog model's window drives the request budget, the measured trigger,
/// and the compaction sizing alike.
#[test]
fn a_catalog_model_sizes_its_budget_and_trigger_from_the_catalog() {
    let config = Config::default();
    let provider = catalog_provider_with_model("acme", "known-model", 200_000);

    let budget = context_budget(&config, Some(&provider), "known-model").expect("budget");
    assert_eq!(budget.window(), 200_000);
    assert_eq!(budget.trigger_window(), 200_000);

    let limits = compaction_settings(&config, Some(&provider), "known-model");
    assert_eq!(limits.limits.window, 200_000);
    assert_eq!(
        limits.limits.keep_recent_tokens,
        shuvarie_llm::tail_budget(200_000, 0)
    );
}

/// The active connection is keyed by its own id, so resolving its catalog
/// provider must go through the connection's catalog id instead of matching
/// the key directly.
#[test]
fn the_active_connection_resolves_its_catalog_provider() {
    let mut connections = Connections::default();
    let connection = ProviderConfig::new("Ollama Cloud", "ollama", Some("k".into()), None)
        .with_catalog(Some("ollama-cloud"));
    connections
        .providers
        .insert("connection-uuid".into(), connection);
    connections.active = Some(shuvarie_config::Active {
        provider: "connection-uuid".into(),
        model: Some("deepseek-v4.1-flash:cloud".into()),
        variant: None,
    });
    let providers = vec![
        catalog_provider_with_model("another", "m", 1_000),
        catalog_provider_with_model("ollama-cloud", "m", 2_000),
    ];
    let resolved =
        active_catalog_provider(&connections, &providers).expect("catalog provider resolved");
    assert_eq!(resolved.id.0, "ollama-cloud");
}

#[test]
fn model_override_resolves_the_matching_default_provider() {
    let connections = connections_with(&[
        ("openai-a", "openai"),
        ("openai-b", "openai"),
        ("anthropic-c", "anthropic"),
    ]);
    let defaults = shuvarie_config::DefaultProvidersConfig {
        use_ids: vec!["openai-b".to_string()],
    };
    assert_eq!(
        resolve_model_override(&connections, &defaults, "openai/gpt-6").unwrap(),
        ("openai-b".to_string(), "gpt-6".to_string())
    );
    // No default entry for anthropic: the first configured provider of
    // the type (lowest id) is used.
    assert_eq!(
        resolve_model_override(&connections, &defaults, "anthropic/claude-x").unwrap(),
        ("anthropic-c".to_string(), "claude-x".to_string())
    );
}

#[test]
fn model_override_last_matching_use_entry_wins() {
    let connections = connections_with(&[("a", "openai"), ("b", "openai"), ("c", "openai")]);
    let defaults = shuvarie_config::DefaultProvidersConfig {
        use_ids: vec!["a".to_string(), "b".to_string()],
    };
    assert_eq!(
        resolve_model_override(&connections, &defaults, "openai/m").unwrap(),
        ("b".to_string(), "m".to_string())
    );
}

#[test]
fn model_override_skips_entries_whose_type_no_longer_matches() {
    // `c` points at an anthropic connection; it must not serve an openai
    // model — the first openai connection wins instead.
    let connections = connections_with(&[("a", "openai"), ("c", "anthropic")]);
    let defaults = shuvarie_config::DefaultProvidersConfig {
        use_ids: vec!["c".to_string()],
    };
    assert_eq!(
        resolve_model_override(&connections, &defaults, "openai/m").unwrap(),
        ("a".to_string(), "m".to_string())
    );
}

#[test]
fn model_override_skips_entries_whose_connection_vanished() {
    let connections = connections_with(&[("a", "openai")]);
    let defaults = shuvarie_config::DefaultProvidersConfig {
        use_ids: vec!["ghost".to_string()],
    };
    assert_eq!(
        resolve_model_override(&connections, &defaults, "openai/m").unwrap(),
        ("a".to_string(), "m".to_string())
    );
}

#[test]
fn model_override_errors() {
    let connections = connections_with(&[("a", "openai")]);
    let defaults = shuvarie_config::DefaultProvidersConfig::default();
    let error = resolve_model_override(&connections, &defaults, "anthropic/m").unwrap_err();
    assert!(
        error.contains("no provider connection of type `anthropic`"),
        "{error}"
    );
    let error = resolve_model_override(&connections, &defaults, "nosuchtype/m").unwrap_err();
    assert!(error.contains("unknown provider type"), "{error}");
    let error = resolve_model_override(&connections, &defaults, "nomodel").unwrap_err();
    assert!(error.contains("expected `<provider>/<model>`"), "{error}");
}

#[test]
fn device_code_handler_forwards_prompts_for_oauth_backed_kinds_only() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(4);
    let handler = device_code_handler(ProviderType::Chatgpt, "ChatGPT".into(), &tx)
        .expect("chatgpt gets a handler");
    handler(shuvarie_llm::DeviceCodePrompt {
        verification_uri: "https://auth.openai.com/codex/device".into(),
        user_code: "ABCD-1234".into(),
    });
    match rx.try_recv().expect("prompt forwarded") {
        Event::AuthPrompt {
            provider,
            verification_uri,
            user_code,
        } => {
            assert_eq!(provider, "ChatGPT");
            assert_eq!(verification_uri, "https://auth.openai.com/codex/device");
            assert_eq!(user_code, "ABCD-1234");
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert!(
        device_code_handler(ProviderType::Copilot, "copilot".into(), &tx).is_some(),
        "copilot gets a handler"
    );
    assert!(
        device_code_handler(ProviderType::Openai, "openai".into(), &tx).is_none(),
        "api-key transports need no device-code handler"
    );
}

#[tokio::test]
async fn auth_provider_login_reports_unknown_provider() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(4);
    handle_auth_provider_login("ghost".into(), &BTreeMap::new(), &HashMap::new(), &tx).await;
    match rx.try_recv().expect("failure reported") {
        Event::AuthFailed { provider, error } => {
            assert_eq!(provider, "ghost");
            assert!(error.contains("unknown provider"), "{error}");
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn auth_provider_login_with_a_static_key_succeeds_off_loop() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(4);
    let mut providers = BTreeMap::new();
    providers.insert(
        "ChatGPT".to_string(),
        ProviderConfig::new("ChatGPT", "chatgpt", Some("tok".into()), None),
    );
    handle_auth_provider_login("ChatGPT".into(), &providers, &HashMap::new(), &tx).await;
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("event within timeout")
        .expect("channel open");
    match event {
        Event::AuthSuccess { provider } => assert_eq!(provider, "ChatGPT"),
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn auth_provider_login_on_api_key_transport_reports_failure() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(4);
    let mut providers = BTreeMap::new();
    providers.insert(
        "OpenAI".to_string(),
        ProviderConfig::new("OpenAI", "openai", Some("sk-x".into()), None),
    );
    handle_auth_provider_login("OpenAI".into(), &providers, &HashMap::new(), &tx).await;
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
        .await
        .expect("event within timeout")
        .expect("channel open");
    match event {
        Event::AuthFailed { provider, error } => {
            assert_eq!(provider, "OpenAI");
            assert!(error.contains("OAuth sign-in"), "{error}");
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn retry_schedule_escalates_and_caps() {
    assert_eq!(RetrySchedule::delay_secs(1), 3);
    assert_eq!(RetrySchedule::delay_secs(2), 5);
    assert_eq!(RetrySchedule::delay_secs(3), 10);
    assert_eq!(RetrySchedule::delay_secs(4), 20);
    assert_eq!(RetrySchedule::delay_secs(5), 30);
    assert_eq!(RetrySchedule::delay_secs(6), 60);
    assert_eq!(RetrySchedule::delay_secs(10), 60);
}

#[test]
fn next_connection_retry_caps_at_max() {
    assert_eq!(next_turn_retry(0, 10), Some((1, 3)));
    assert_eq!(next_turn_retry(1, 10), Some((2, 5)));
    assert_eq!(next_turn_retry(4, 10), Some((5, 30)));
    assert_eq!(next_turn_retry(5, 10), Some((6, 60)));
    assert_eq!(next_turn_retry(9, 10), Some((10, 60)));
    assert_eq!(next_turn_retry(10, 10), None);
    assert_eq!(next_turn_retry(11, 10), None);
    assert_eq!(next_turn_retry(0, 0), None, "0 = no retry");
    assert_eq!(next_turn_retry(0, 1), Some((1, 3)));
    assert_eq!(next_turn_retry(1, 1), None);
}

/// Only content counts as an attempt getting going: an empty text or reasoning
/// item reports nothing that happened, so an attempt whose sole item is one of
/// those never got anywhere and its failure continues the chain.
#[test]
fn progress_is_content_not_bookkeeping() {
    assert!(!shows_progress(&StreamItem::Delta {
        text: String::new(),
        parent: None,
    }));
    assert!(!shows_progress(&StreamItem::Reasoning {
        text: String::new(),
        parent: None,
    }));
    assert!(!shows_progress(&StreamItem::Overflow));
    assert!(!shows_progress(&StreamItem::Error {
        message: "boom".into(),
        reason: "Turn error".into(),
    }));
    assert!(shows_progress(&StreamItem::Delta {
        text: "half ".into(),
        parent: None,
    }));
    assert!(shows_progress(&StreamItem::Reasoning {
        text: "thinking".into(),
        parent: None,
    }));
    assert!(shows_progress(&main_tool_start("grep", "c1")));
    assert!(shows_progress(&main_tool_result("grep", "c1")));
    assert!(
        shows_progress(&StreamItem::Usage {
            usage: TokenUsage::default(),
            parent: None,
        }),
        "a request that completed is progress, streamed text or not"
    );
}

#[tokio::test]
async fn stream_events_forward_and_accumulate_usage() {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(16);

    let stream: shuvarie_llm::StreamStream = Box::pin(futures_util::stream::iter(vec![
        StreamItem::Delta {
            text: "hello ".into(),
            parent: None,
        },
        StreamItem::Usage {
            usage: TokenUsage::new()
                .input_tokens(Some(10))
                .output_tokens(Some(20))
                .total_tokens(Some(30)),
            parent: None,
        },
        StreamItem::Delta {
            text: "world".into(),
            parent: None,
        },
        StreamItem::Done {
            text: "hello world".into(),
            usage: TokenUsage::new()
                .input_tokens(Some(10))
                .output_tokens(Some(20))
                .total_tokens(Some(30)),
        },
    ]));

    let session_shared = session.clone();
    let store = Store::open_in_memory().await.unwrap();
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, _stream_done_rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    let mut deltas = String::new();
    let mut saw_done = false;
    let mut saw_live_usage = false;
    let mut snapshot = None;
    for _ in 0..8 {
        match event_rx.recv().await {
            Some(Event::TokenReceived { content }) => deltas.push_str(&content),
            Some(Event::StreamDone { .. }) => saw_done = true,
            Some(Event::UsageUpdate { usage, .. }) => {
                assert_eq!(
                    usage.total_tokens,
                    Some(30),
                    "per-request usage passes through"
                );
                saw_live_usage = true;
            }
            Some(Event::UsageSnapshot { usage, cost }) => {
                snapshot = Some((usage, cost));
            }
            Some(_) => {}
            None => break,
        }
        if saw_done && snapshot.is_some() {
            break;
        }
    }
    assert_eq!(deltas, "hello world");
    assert!(
        saw_done && saw_live_usage,
        "live usage and snapshot both emitted"
    );
    let (snapshot_usage, snapshot_cost) = snapshot.expect("UsageSnapshot after the turn");
    assert_eq!(
        snapshot_usage.total_tokens,
        Some(30),
        "snapshot is session-total"
    );
    assert_eq!(snapshot_usage.input_tokens, Some(10));
    assert_eq!(snapshot_usage.output_tokens, Some(20));
    assert_eq!(snapshot_cost, 0.0, "no catalog provider, zero cost");
    let guard = session.lock().await;
    assert_eq!(guard.messages.len(), 1);
    assert_eq!(guard.messages[0].content, "hello world");
    assert_eq!(guard.tokens, 30);
    assert_eq!(guard.input_tokens, 10);
    assert_eq!(guard.output_tokens, 20);
}

#[tokio::test]
async fn committed_turn_records_model_use_and_broadcasts() {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(16);

    let stream: shuvarie_llm::StreamStream =
        Box::pin(futures_util::stream::iter(vec![StreamItem::Done {
            text: "hi".into(),
            usage: TokenUsage::default(),
        }]));

    let session_shared = session.clone();
    let mut store = Store::open_in_memory().await.unwrap();
    let store_shared = store.clone();
    let id = store.create_session("t", None, None, None).await.unwrap();
    session.lock().await.id = Some(id);
    let attribution = shuvarie_db::Attribution {
        model_code: Some("test-org/test-model".into()),
        scene: Some("Plan".into()),
    };
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState {
        attribution: attribution.clone(),
        ..TurnState::default()
    }));
    let (stream_done_tx, _stream_done_rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store_shared,
            "ollama-model".into(),
            attribution,
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    let mut saw_used = None;
    while let Some(event) = event_rx.recv().await {
        if let Event::ModelUsed { models, .. } = event {
            saw_used = Some(models);
        }
    }
    assert_eq!(
        saw_used,
        Some(vec![crate::session::ModelUsage {
            code: "test-org/test-model".into(),
            scene: Some("Plan".into()),
        }])
    );
    assert_eq!(
        session.lock().await.models_used,
        saw_used.expect("ModelUsed broadcast"),
        "the session records the same list"
    );
    let stored: shuvarie_db::StoredSession = store.load_session(id).await.unwrap();
    assert_eq!(
        stored.messages[0].model_code.as_deref(),
        Some("test-org/test-model")
    );
    assert_eq!(stored.messages[0].scene.as_deref(), Some("Plan"));
}

/// A multi-call turn commits the *last* main-stream request's usage on its
/// reply row, not rig's run-aggregate. The aggregate sums every call the run
/// made and can dwarf the context window; restoring it as the session's usage
/// anchor stops the next turn's first call — and every resumption after it,
/// since each reloads the same row — against a conversation that never
/// existed.
#[tokio::test]
async fn committed_turn_persists_the_last_main_request_usage() {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);

    // Two completed calls (a tool turn, then the reply): the stream reports
    // each call's own usage, then `Done` carries rig's aggregate of both.
    let call_one = TokenUsage::new()
        .input_tokens(Some(40_000))
        .output_tokens(Some(500))
        .total_tokens(Some(40_500));
    let call_two = TokenUsage::new()
        .input_tokens(Some(50_000))
        .output_tokens(Some(600))
        .total_tokens(Some(50_600));
    let stream: shuvarie_llm::StreamStream = Box::pin(futures_util::stream::iter(vec![
        StreamItem::Usage {
            usage: call_one,
            parent: None,
        },
        StreamItem::Usage {
            usage: call_two,
            parent: None,
        },
        StreamItem::Done {
            text: "done".into(),
            usage: call_one + call_two,
        },
    ]));

    let session_shared = session.clone();
    let mut store = Store::open_in_memory().await.unwrap();
    let store_shared = store.clone();
    let id = store.create_session("t", None, None, None).await.unwrap();
    session.lock().await.id = Some(id);
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, _stream_done_rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store_shared,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    while event_rx.recv().await.is_some() {}

    let stored = store.load_session(id).await.unwrap();
    let row = &stored.messages[0];
    assert_eq!(
        row.request.total_tokens,
        Some(50_600),
        "the reply row carries the last call's usage, not the run's sum"
    );
    assert_eq!(row.request.input_tokens, Some(50_000));
    assert_eq!(
        row.total_tokens, 91_100,
        "the row's columns still hold the turn's combined totals"
    );
    // What a reload restores is the same measurement the live anchor holds.
    assert_eq!(
        session.lock().await.last_usage.unwrap().total_tokens,
        Some(50_600)
    );
}

#[tokio::test]
async fn stream_error_schedules_turn_retry_and_leaves_session_clean() {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(16);

    let stream: shuvarie_llm::StreamStream = Box::pin(futures_util::stream::iter(vec![
        StreamItem::Delta {
            text: "partial".into(),
            parent: None,
        },
        StreamItem::Error {
            message: "boom".into(),
            reason: "Turn error".into(),
        },
    ]));

    let session_shared = session.clone();
    let store = Store::open_in_memory().await.unwrap();
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, mut stream_done_rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    // A turn error no longer surfaces as `StreamError`: it schedules the
    // timeout retry, so the run loop resumes the turn after a backoff.
    let outcome = stream_done_rx.recv().await.expect("outcome reported");
    assert_eq!(
        outcome,
        StreamOutcome::RetryableFailure {
            reason: "Turn error".into(),
            message: "boom".into(),
            progressed: true,
        },
    );
    // No `StreamError` either: only the run loop emits one, after
    // `[retry].max-retries` is exhausted.
    while let Some(event) = event_rx.recv().await {
        assert!(
            !matches!(event, Event::StreamError { .. }),
            "a turn error must not surface as StreamError: {event:?}"
        );
    }
    let guard = session.lock().await;
    assert!(guard.messages.is_empty(), "no assistant message on error");
}

#[tokio::test]
async fn stream_done_waits_for_queued_worker_items_to_drain() {
    // Mirrors the production merge shape (`select_all`, main stream
    // first): a worker's `ToolResult` queued behind an immediately-ready
    // main stream must still be delivered before `Event::StreamDone`, so
    // the TUI finishes every tool block before committing the turn.
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(16);

    let done = StreamItem::Done {
        text: "final".into(),
        usage: TokenUsage::new()
            .input_tokens(Some(10))
            .output_tokens(Some(20))
            .total_tokens(Some(30)),
    };
    let worker_result = subagent_tool_result("spawn-1", "w1");
    let worker_request_usage = StreamItem::Usage {
        usage: TokenUsage::new()
            .input_tokens(Some(5))
            .output_tokens(Some(7))
            .total_tokens(Some(12)),
        parent: Some("spawn-1".into()),
    };
    let (worker_tx, worker_rx) = tokio::sync::mpsc::channel::<StreamItem>(8);
    let _ = worker_tx.send(worker_request_usage).await;
    let _ = worker_tx.send(worker_result).await;
    drop(worker_tx);
    let streams: Vec<
        std::pin::Pin<Box<dyn futures_util::stream::Stream<Item = StreamItem> + Send>>,
    > = vec![
        Box::pin(futures_util::stream::iter(vec![done])),
        Box::pin(futures_util::stream::unfold(
            worker_rx,
            |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
        )),
    ];
    let stream: shuvarie_llm::StreamStream = Box::pin(futures_util::stream::select_all(streams));

    let session_shared = session.clone();
    let store = Store::open_in_memory().await.unwrap();
    let worker_usage = Arc::new(std::sync::Mutex::new(
        TokenUsage::new()
            .input_tokens(Some(5))
            .output_tokens(Some(7))
            .total_tokens(Some(12)),
    ));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, mut stream_done_rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    let mut done_seen = false;
    let mut saw_tool_result_before_done = false;
    let mut saw_live_usage = false;
    let mut saw_snapshot = false;
    loop {
        match event_rx.recv().await {
            Some(Event::ToolFinished { name, .. }) if name == "grep" => {
                assert!(!done_seen, "ToolFinished must precede StreamDone");
                saw_tool_result_before_done = true;
            }
            Some(Event::StreamDone { .. }) => done_seen = true,
            Some(Event::UsageUpdate {
                usage,
                context_tokens,
                ..
            }) => {
                assert_eq!(
                    usage.total_tokens,
                    Some(12),
                    "worker request usage passes through"
                );
                assert_eq!(
                    context_tokens,
                    Some(12),
                    "worker usage carries its own context footprint"
                );
                saw_live_usage = true;
            }
            Some(Event::UsageSnapshot { usage, .. }) => {
                assert_eq!(
                    usage.input_tokens,
                    Some(15),
                    "snapshot combines manager + worker"
                );
                saw_snapshot = true;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_tool_result_before_done);
    assert!(done_seen, "StreamDone still emitted after the drain");
    assert!(saw_live_usage, "worker request emitted live usage");
    assert!(saw_snapshot, "turn end emitted UsageSnapshot");
    assert!(stream_done_rx.recv().await.is_some(), "outcome still sent");
    let guard = session.lock().await;
    assert_eq!(guard.tokens, 42, "session accumulates combined usage");
}

#[tokio::test]
async fn worker_events_forward_and_usage_accumulates() {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(16);

    let stream: shuvarie_llm::StreamStream = Box::pin(futures_util::stream::iter(vec![
        subagent_start("w1"),
        subagent_tool_start("w1", "t1"),
        subagent_tool_result("w1", "t1"),
        subagent_result("w1"),
        StreamItem::Usage {
            usage: TokenUsage::new()
                .input_tokens(Some(10))
                .output_tokens(Some(20))
                .total_tokens(Some(30)),
            parent: None,
        },
        StreamItem::Done {
            text: "done".into(),
            usage: TokenUsage::new()
                .input_tokens(Some(10))
                .output_tokens(Some(20))
                .total_tokens(Some(30)),
        },
    ]));

    let session_shared = session.clone();
    let store = Store::open_in_memory().await.unwrap();
    let worker_usage = Arc::new(std::sync::Mutex::new(
        TokenUsage::new()
            .input_tokens(Some(5))
            .output_tokens(Some(7))
            .total_tokens(Some(12)),
    ));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, _stream_done_rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    let mut saw_worker_start = false;
    let mut saw_worker_tool = false;
    let mut saw_worker_finish = false;
    let mut saw_live_usage = false;
    let mut saw_snapshot = false;
    loop {
        match event_rx.recv().await {
            Some(Event::SubagentStarted { call_id, .. }) if call_id == "w1" => {
                saw_worker_start = true;
            }
            Some(Event::ToolStarted { parent, .. }) if parent.as_deref() == Some("w1") => {
                saw_worker_tool = true;
            }
            Some(Event::SubagentFinished { call_id, ok, .. }) if call_id == "w1" => {
                saw_worker_finish = ok;
            }
            Some(Event::UsageUpdate {
                usage,
                context_tokens,
                ..
            }) => {
                assert_eq!(
                    usage.total_tokens,
                    Some(30),
                    "manager request usage passes through"
                );
                assert_eq!(
                    context_tokens,
                    Some(30),
                    "main-stream usage carries its context footprint"
                );
                saw_live_usage = true;
            }
            Some(Event::UsageSnapshot { usage, .. }) => {
                assert_eq!(usage.input_tokens, Some(15), "manager + worker input");
                assert_eq!(usage.output_tokens, Some(27), "manager + worker output");
                assert_eq!(usage.total_tokens, Some(42), "manager + worker total");
                saw_snapshot = true;
            }
            Some(Event::StreamDone { .. }) => {}
            Some(_) => {}
            None => break,
        }
    }
    assert!(saw_worker_start, "expected SubagentStarted");
    assert!(saw_worker_tool, "expected nested tool event");
    assert!(saw_worker_finish, "expected SubagentFinished");
    assert!(saw_live_usage, "expected live UsageUpdate");
    assert!(saw_snapshot, "expected turn-end UsageSnapshot");
    let guard = session.lock().await;
    assert_eq!(guard.tokens, 42, "session accumulates combined usage");
    assert_eq!(guard.input_tokens, 15);
    assert_eq!(guard.output_tokens, 27);
}

#[tokio::test]
async fn overflow_without_plan_reports_error_without_compaction_events() {
    // A session with no persisted id has nothing compactable: the overflow
    // path must still emit the budget StreamError and the Overflowed
    // outcome, but no CompactionStarted/Finished pair (there is no
    // summarizer call to bracket).
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(16);

    let stream: shuvarie_llm::StreamStream =
        Box::pin(futures_util::stream::iter(vec![StreamItem::Overflow]));

    let session_shared = session.clone();
    let store = Store::open_in_memory().await.unwrap();
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, mut stream_done_rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    let mut budget_error = false;
    let mut unexpected = false;
    loop {
        match event_rx.recv().await {
            Some(Event::StreamError { error }) => {
                assert!(error.contains("context budget exceeded"));
                budget_error = true;
            }
            Some(Event::CompactionStarted) | Some(Event::CompactionFinished) => {
                unexpected = true;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(budget_error, "overflow must report the budget error");
    assert!(
        !unexpected,
        "no compaction events without a compaction plan"
    );
    assert_eq!(
        stream_done_rx.recv().await,
        Some(StreamOutcome::Overflowed { compacted: false }),
        "uncompacted overflow outcome"
    );
}

/// Spawn the stream task over a fixed item list with a store-backed
/// session row, mirroring production where the session row exists before
/// the stream starts.
async fn spawn_preempt_stream(
    items: Vec<StreamItem>,
    steer: SteerSignal,
    deny_cut: crate::permissions::DenyCut,
    tool_concurrency: usize,
) -> (
    Arc<Mutex<Session>>,
    tokio::sync::mpsc::Receiver<Event>,
    tokio::sync::mpsc::Receiver<StreamOutcome>,
) {
    spawn_stream_core(
        Box::pin(futures_util::stream::iter(items)),
        steer,
        deny_cut,
        tool_concurrency,
    )
    .await
}

async fn spawn_stream_core(
    stream: shuvarie_llm::StreamStream,
    steer: SteerSignal,
    deny_cut: crate::permissions::DenyCut,
    tool_concurrency: usize,
) -> (
    Arc<Mutex<Session>>,
    tokio::sync::mpsc::Receiver<Event>,
    tokio::sync::mpsc::Receiver<StreamOutcome>,
) {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("preempt", None, None, None)
        .await
        .unwrap();
    session.lock().await.id = Some(id);
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, stream_done_rx) = tokio::sync::mpsc::channel(1);
    let session_shared = session.clone();
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            steer,
            deny_cut,
            tool_concurrency,
            None,
        )
        .await;
    });
    (session, event_rx, stream_done_rx)
}

fn main_tool_start(name: &str, call_id: &str) -> StreamItem {
    StreamItem::ToolStart {
        name: name.into(),
        args: serde_json::json!({}),
        parent: None,
        call_id: call_id.into(),
    }
}

fn main_tool_result(name: &str, call_id: &str) -> StreamItem {
    StreamItem::ToolResult {
        name: name.into(),
        output: "ok".into(),
        ok: true,
        parent: None,
        file_change: None,
        streams: None,
        call_id: call_id.into(),
    }
}

/// A `subagent` spawn opened by the main agent under `call_id`.
fn subagent_start(call_id: &str) -> StreamItem {
    StreamItem::SubagentStart {
        title: "Look around".into(),
        instruction: "look around".into(),
        call_id: call_id.into(),
    }
}

/// The `subagent` spawn's own result: the tool result of the `subagent` call,
/// carrying the spawn's final report.
fn subagent_result(call_id: &str) -> StreamItem {
    StreamItem::ToolResult {
        name: shuvarie_llm::SUBAGENT_TOOL_NAME.into(),
        output: "summary".into(),
        ok: true,
        parent: None,
        file_change: None,
        streams: None,
        call_id: call_id.into(),
    }
}

/// One of a subagent spawn's own tool calls returning, tagged with the spawn
/// it ran inside.
fn subagent_tool_result(parent: &str, call_id: &str) -> StreamItem {
    StreamItem::ToolResult {
        name: "grep".into(),
        output: "found".into(),
        ok: true,
        parent: Some(parent.into()),
        file_change: None,
        streams: None,
        call_id: call_id.into(),
    }
}

/// One of a subagent spawn's own tool calls starting, tagged with the spawn.
fn subagent_tool_start(parent: &str, call_id: &str) -> StreamItem {
    StreamItem::ToolStart {
        name: "grep".into(),
        args: serde_json::json!({}),
        parent: Some(parent.into()),
        call_id: call_id.into(),
    }
}
#[tokio::test]
async fn steered_prompt_cuts_after_text_segment_before_tools_run() {
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            StreamItem::Delta {
                text: "plan".into(),
                parent: None,
            },
            main_tool_start("read_file", "c1"),
            main_tool_result("read_file", "c1"),
            StreamItem::Done {
                text: "plan".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut saw_cancel = false;
    let mut saw_tool = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::ToolStarted { .. } => saw_tool = true,
            Event::StreamCancelled => {
                saw_cancel = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_cancel, "cut emitted StreamCancelled");
    assert!(
        !saw_tool,
        "the committed tool call must never execute once steered"
    );
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Preempted));
    let guard = session.lock().await;
    assert_eq!(
        guard.messages.last().map(|m| m.content.as_str()),
        Some("plan"),
        "partial text persisted as the interrupted assistant message"
    );
    assert!(guard.tool_records.is_empty(), "no tool ran");
}

#[tokio::test]
async fn steered_prompt_cuts_after_thinking_segment() {
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            StreamItem::Reasoning {
                text: "thinking it through".into(),
                parent: None,
            },
            StreamItem::Delta {
                text: "the answer".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "the answer".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut saw_cancel = false;
    let mut saw_token = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::TokenReceived { .. } => saw_token = true,
            Event::StreamCancelled => {
                saw_cancel = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_cancel);
    assert!(
        !saw_token,
        "text following the thinking segment must never stream"
    );
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Preempted));
    let guard = session.lock().await;
    assert_eq!(guard.messages.len(), 1);
    assert_eq!(guard.messages[0].content, "");
    assert_eq!(guard.interrupted.get(&0), Some(&true));
    let reasoning = guard.reasoning.get(&0).expect("reasoning persisted");
    assert_eq!(reasoning.len(), 1);
    assert_eq!(reasoning[0].text, "thinking it through");
}

#[tokio::test]
async fn steered_prompt_waits_for_full_turn_without_boundary() {
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            StreamItem::Delta {
                text: "hi".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "hi".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut saw_done = false;
    while let Some(event) = event_rx.recv().await {
        if matches!(event, Event::StreamDone { .. }) {
            saw_done = true;
        }
    }
    assert!(saw_done, "no boundary crossed: the turn completes normally");
    assert_eq!(
        stream_done_rx.recv().await,
        Some(StreamOutcome::Finished),
        "armed steering must not preempt a turn that never crosses a boundary"
    );
    let guard = session.lock().await;
    assert!(guard.interrupted.is_empty(), "turn committed cleanly");
}

#[tokio::test]
async fn steered_prompt_ignores_worker_activity() {
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            subagent_start("w1"),
            subagent_tool_start("w1", "t1"),
            subagent_tool_result("w1", "t1"),
            StreamItem::Delta {
                text: "straggler-era delta".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "x".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    // The worker's internal tool call is not the batch settling (the
    // worker tool itself is still running), so no cut may fire — the
    // following text delta streams and the turn completes normally.
    let mut saw_token = false;
    let mut saw_cancel = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::TokenReceived { .. } => saw_token = true,
            Event::StreamCancelled => saw_cancel = true,
            _ => {}
        }
    }
    assert!(saw_token, "worker activity must not trigger the cut");
    assert!(!saw_cancel);
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Finished));
    assert!(
        session.lock().await.interrupted.is_empty(),
        "the turn committed cleanly"
    );
}

#[tokio::test]
async fn steered_prompt_cuts_when_worker_batch_settles() {
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            subagent_start("w1"),
            subagent_tool_start("w1", "t1"),
            subagent_tool_result("w1", "t1"),
            subagent_result("w1"),
            StreamItem::Delta {
                text: "next round".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "next round".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut saw_subagent_finish = false;
    let mut saw_cancel = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::SubagentFinished { .. } => saw_subagent_finish = true,
            Event::StreamCancelled => {
                saw_cancel = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_subagent_finish);
    assert!(saw_cancel, "cut fires after the spawn settles");
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Preempted));
    let guard = session.lock().await;
    assert_eq!(
        guard.tool_records.len(),
        1,
        "the spawn is the one persisted call: its inner tools live in the transcript"
    );
    assert_eq!(guard.tool_records[0].name, "subagent");
    assert!(
        matches!(
            guard.tool_records[0].transcript.as_slice(),
            [crate::tool_record::SubagentItem::Tool { name, ok: true, .. }] if name == "grep"
        ),
        "the spawn's inner chat rode along: {:?}",
        guard.tool_records[0].transcript
    );
}

#[tokio::test]
async fn steered_prompt_cuts_only_after_whole_multi_tool_batch() {
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            main_tool_start("read_file", "c1"),
            main_tool_start("read_file", "c2"),
            main_tool_result("read_file", "c1"),
            main_tool_result("read_file", "c2"),
            StreamItem::Delta {
                text: "next round".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "next round".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut tool_finishes = 0;
    let mut saw_cancel = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::ToolFinished { .. } => tool_finishes += 1,
            Event::StreamCancelled => {
                saw_cancel = true;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        tool_finishes, 2,
        "both batch results surface before the cut"
    );
    assert!(saw_cancel, "cut fires once the whole batch settled");
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Preempted));
    assert_eq!(session.lock().await.tool_records.len(), 2);
}

#[tokio::test]
async fn permission_deny_cuts_the_turn_after_the_denied_result() {
    let deny_cut = DenyCut::default();
    let wait_cut = deny_cut.clone();
    let stream: shuvarie_llm::StreamStream = Box::pin(
        futures_util::stream::iter(vec![
            main_tool_start("read_file", "c1"),
            StreamItem::ToolResult {
                name: "read_file".into(),
                output: "permission denied: paths: deny \".env\"".into(),
                ok: false,
                parent: None,
                file_change: None,
                streams: None,
                call_id: "c1".into(),
            },
            StreamItem::Done {
                text: "the model keeps going".into(),
                usage: TokenUsage::default(),
            },
        ])
        .enumerate()
        .then(move |(i, item)| {
            let wait_cut = wait_cut.clone();
            async move {
                // The tool denies while its call runs: the producer only
                // yields the result once the denial happened.
                if i == 1 {
                    while !wait_cut.is_set() {
                        tokio::task::yield_now().await;
                    }
                }
                item
            }
        }),
    );
    let (session, mut event_rx, mut stream_done_rx) =
        spawn_stream_core(stream, SteerSignal::default(), deny_cut.clone(), 1).await;

    // The tool denies while its call runs: after the start, before the
    // result is streamed.
    let mut saw_start = false;
    let denied;
    loop {
        let event = event_rx.recv().await.expect("events before the cut");
        match event {
            Event::ToolStarted { .. } => {
                saw_start = true;
                deny_cut.trigger();
            }
            Event::ToolFinished { ok, output, .. } => {
                denied = Some((ok, output));
                break;
            }
            _ => {}
        }
    }
    assert!(saw_start);
    let (ok, output) = denied.expect("the denied call finished before the cut");
    assert!(!ok, "the denial is a failed result");
    assert!(
        output.contains("permission denied"),
        "the denial reason stays visible: {output}"
    );

    let mut saw_cancel = false;
    while let Some(event) = event_rx.recv().await {
        if matches!(event, Event::StreamCancelled) {
            saw_cancel = true;
            break;
        }
    }
    assert!(saw_cancel, "the denial cut emits StreamCancelled");
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Preempted));
    assert!(!deny_cut.is_set(), "the stream task consumed the signal");

    let guard = session.lock().await;
    assert_eq!(guard.interrupted.get(&0), Some(&true));
    assert_eq!(guard.tool_records.len(), 1);
    let record = &guard.tool_records[0];
    assert!(
        !record.killed,
        "the denied call returned, so it is not killed"
    );
    assert!(!record.ok);
    assert!(
        record.output.contains("permission denied"),
        "{:#}",
        record.output
    );
}

#[tokio::test]
async fn deny_after_done_cannot_discard_a_finished_turn() {
    let deny_cut = DenyCut::default();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            main_tool_start("grep", "c1"),
            main_tool_result("grep", "c1"),
            StreamItem::Done {
                text: "the reply".into(),
                usage: TokenUsage::default(),
            },
        ],
        SteerSignal::default(),
        deny_cut.clone(),
        1,
    )
    .await;

    let mut saw_done = false;
    let mut saw_cancel = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::StreamDone { .. } => {
                saw_done = true;
                deny_cut.trigger();
            }
            Event::StreamCancelled => {
                saw_cancel = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_done, "the finished turn committed");
    assert!(
        !saw_cancel,
        "a straggling denial cannot cut a finished turn"
    );
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Finished));
    let guard = session.lock().await;
    assert!(guard.interrupted.is_empty());
    assert_eq!(
        guard.messages.last().map(|m| m.content.as_str()),
        Some("the reply")
    );
}

#[tokio::test]
async fn steered_prompt_waits_for_thinking_to_complete() {
    // Mid-segment deltas continue the running thinking action: the cut
    // fires only once the segment completed (the text action starting),
    // and the text delta is consumed without streaming.
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            StreamItem::Reasoning {
                text: "first burst".into(),
                parent: None,
            },
            StreamItem::Reasoning {
                text: " — second burst".into(),
                parent: None,
            },
            StreamItem::Delta {
                text: "the answer".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "the answer".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut reasoning_chunks = 0;
    let mut saw_token = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::ReasoningReceived { .. } => reasoning_chunks += 1,
            Event::TokenReceived { .. } => saw_token = true,
            Event::StreamCancelled => break,
            _ => {}
        }
    }
    assert_eq!(
        reasoning_chunks, 2,
        "both thinking deltas stream before the cut"
    );
    assert!(!saw_token, "the text action never streams once steered");
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Preempted));
    let guard = session.lock().await;
    assert_eq!(guard.interrupted.get(&0), Some(&true));
    let reasoning = guard.reasoning.get(&0).expect("reasoning persisted");
    assert_eq!(reasoning.len(), 1, "both bursts append into one segment");
    assert_eq!(reasoning[0].text, "first burst — second burst");
}

#[tokio::test]
async fn steered_prompt_waits_for_text_to_complete() {
    // Steering while the model writes its answer waits for that segment to
    // complete; with no further action the turn finishes normally and the
    // prompt is dispatched at turn end (committed cleanly).
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            StreamItem::Delta {
                text: "one".into(),
                parent: None,
            },
            StreamItem::Delta {
                text: " two".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "one two".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut tokens = 0;
    while let Some(event) = event_rx.recv().await {
        if let Event::TokenReceived { .. } = event {
            tokens += 1;
        }
    }
    assert_eq!(tokens, 2, "the whole text segment streams");
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Finished));
    let guard = session.lock().await;
    assert!(guard.interrupted.is_empty(), "turn committed cleanly");
}

#[tokio::test]
async fn steered_prompt_cuts_when_worker_straggler_result_lags() {
    // A subagent's inner tool result may straggle past the spawn's result
    // on the merged stream; the lagging pair must not keep the main batch
    // from settling, so the cut still fires.
    let steer = SteerSignal::default();
    steer.arm();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            subagent_start("w1"),
            subagent_tool_start("w1", "t1"),
            subagent_result("w1"),
            subagent_tool_result("w1", "t1"),
            StreamItem::Delta {
                text: "next round".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "next round".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut saw_straggler = false;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::ToolFinished { name, .. } if name == "grep" => {
                saw_straggler = true;
            }
            Event::StreamCancelled => break,
            _ => {}
        }
    }
    assert!(
        saw_straggler,
        "the lagging worker-internal result still surfaces"
    );
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Preempted));
    let guard = session.lock().await;
    assert_eq!(guard.tool_records.len(), 1);
}

#[tokio::test]
async fn unarmed_signal_never_cuts() {
    let steer = SteerSignal::default();
    let (session, mut event_rx, mut stream_done_rx) = spawn_preempt_stream(
        vec![
            StreamItem::Delta {
                text: "a".into(),
                parent: None,
            },
            main_tool_start("read_file", "c1"),
            main_tool_result("read_file", "c1"),
            StreamItem::Done {
                text: "a".into(),
                usage: TokenUsage::default(),
            },
        ],
        steer,
        DenyCut::default(),
        1,
    )
    .await;

    let mut saw_cancel = false;
    while let Some(event) = event_rx.recv().await {
        if matches!(event, Event::StreamCancelled) {
            saw_cancel = true;
        }
    }
    assert!(!saw_cancel);
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Finished));
    assert!(session.lock().await.interrupted.is_empty());
}

#[tokio::test]
async fn steered_prompt_cuts_mid_stream_when_armed_between_actions() {
    // Drives the stream from a channel so the signal can be armed after
    // the text action started, mirroring a user submitting mid-stream:
    // the cut lands at the next action boundary (before the second tool
    // call executes).
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("interleaved", None, None, None)
        .await
        .unwrap();
    session.lock().await.id = Some(id);
    let (item_tx, item_rx) = tokio::sync::mpsc::channel::<StreamItem>(8);
    let stream: shuvarie_llm::StreamStream =
        Box::pin(futures_util::stream::unfold(item_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, mut stream_done_rx) = tokio::sync::mpsc::channel(1);
    let steer = SteerSignal::default();
    let session_shared = session.clone();
    let steer_shared = steer.clone();
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state,
            stream_done_tx,
            steer_shared,
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    let _ = item_tx
        .send(StreamItem::Delta {
            text: "working".into(),
            parent: None,
        })
        .await;
    match event_rx.recv().await {
        Some(Event::TokenReceived { content }) => assert_eq!(content, "working"),
        other => panic!("expected token event, got {other:?}"),
    }
    let _ = item_tx.send(main_tool_start("edit_file", "c1")).await;
    match event_rx.recv().await {
        Some(Event::ToolStarted { name, .. }) => assert_eq!(name, "edit_file"),
        other => panic!("expected tool start, got {other:?}"),
    }
    // The user steers while the tool runs; the cut must wait for the
    // batch to settle, then fire before the next segment.
    steer.arm();
    let _ = item_tx.send(main_tool_result("edit_file", "c1")).await;
    match event_rx.recv().await {
        Some(Event::ToolFinished { name, .. }) => assert_eq!(name, "edit_file"),
        other => panic!("expected tool finish, got {other:?}"),
    }
    let _ = item_tx
        .send(StreamItem::Delta {
            text: "should never stream".into(),
            parent: None,
        })
        .await;
    // The interrupted-turn persist broadcasts the model use before the
    // cancellation surfaces, and the turn's metadata just ahead of it; skip
    // both.
    let cancellation = loop {
        match event_rx.recv().await {
            Some(Event::ModelUsed { .. } | Event::TurnMeta { .. }) => continue,
            other => break other,
        }
    };
    match cancellation {
        Some(Event::StreamCancelled) => {}
        other => panic!("expected cancellation at the boundary, got {other:?}"),
    }
    assert_eq!(stream_done_rx.recv().await, Some(StreamOutcome::Preempted));
    drop(item_tx);
    let guard = session.lock().await;
    assert_eq!(guard.messages.len(), 1);
    assert_eq!(guard.messages[0].content, "working");
    assert_eq!(guard.interrupted.get(&0), Some(&true));
    assert_eq!(guard.tool_records.len(), 1);
}

#[tokio::test]
async fn interrupted_turn_persists_pending_tools_as_killed() {
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store.create_session("cut", None, None, None).await.unwrap();
    {
        let mut guard = session.lock().await;
        guard.id = Some(id);
        guard.push_user("go");
    }
    store
        .append_message(id, None, shuvarie_llm::Role::User, "go")
        .await
        .unwrap();
    let user_row = store.load_session(id).await.unwrap().messages[0].id;
    let assistant = store
        .append_message(id, Some(user_row), shuvarie_llm::Role::Assistant, "")
        .await
        .unwrap();

    let turn_state = Arc::new(Mutex::new(TurnState {
        assistant_message_id: Some(assistant.id),
        assistant_seq: 1,
        text_segments: vec![shuvarie_db::TextSegment {
            after_tool: 0,
            text: "partial".into(),
        }],
        tool_records: vec![crate::tool_record::ToolRecord {
            name: "read_file".into(),
            args_json: "{}".into(),
            output: "out".into(),
            stderr: String::new(),
            ok: true,
            killed: false,
            worker: None,
            message_id: assistant.id,
            message_seq: 1,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 5,
            transcript: Vec::new(),
        }],
        pending_tools: vec![PendingToolCall {
            call_id: "c2".into(),
            name: "run_shell".into(),
            args_json: r#"{"command":"sleep 30"}"#.into(),
            started: std::time::Instant::now(),
        }],
        attribution: shuvarie_db::Attribution {
            model_code: Some("acme/model-x".into()),
            scene: Some("Plan".into()),
        },
        started: Some(std::time::Instant::now() - std::time::Duration::from_millis(1_500)),
        ..TurnState::default()
    }));

    persist_interrupted_turn(
        Some(turn_state.clone()),
        &mut store,
        &Some(session.clone()),
        &event_tx,
    )
    .await;

    let stored = store.load_session(id).await.unwrap();
    let killed: Vec<_> = stored.tool_calls.iter().filter(|tc| tc.killed).collect();
    let finished: Vec<_> = stored.tool_calls.iter().filter(|tc| !tc.killed).collect();
    assert_eq!(killed.len(), 1, "the pending call persists as killed");
    assert!(finished.is_empty(), "only the kill was written here");
    assert_eq!(killed[0].name, "run_shell");
    assert_eq!(killed[0].seq, 1, "seq continues after the finished calls");
    assert!(!killed[0].ok);
    assert_eq!(killed[0].message_id, assistant.id);

    let guard = session.lock().await;
    assert_eq!(guard.messages.len(), 2);
    assert_eq!(guard.interrupted.get(&1), Some(&true));
    assert_eq!(guard.tool_records.len(), 2);
    assert!(!guard.tool_records[0].killed);
    assert!(guard.tool_records[1].killed);
    assert_eq!(guard.tool_records[1].message_seq, 1);
    assert_eq!(guard.tool_records[1].name, "run_shell");

    // The cut turn keeps the clock it started with and the model that ran it,
    // on the row and in the session's per-turn map.
    let duration_ms = stored.messages[1].duration_ms.expect("a measured duration");
    assert!(
        (1_500..30_000).contains(&duration_ms),
        "duration {duration_ms} covers the turn's clock"
    );
    assert_eq!(
        stored.messages[1].model_code.as_deref(),
        Some("acme/model-x")
    );
    assert_eq!(stored.messages[1].scene.as_deref(), Some("Plan"));
    assert_eq!(
        guard.message_meta.get(&1),
        Some(&crate::MessageMeta {
            model_code: Some("acme/model-x".into()),
            scene: Some("Plan".into()),
            duration_ms: Some(duration_ms),
        })
    );
}

#[tokio::test]
async fn tool_result_clears_the_pending_call() {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("settle", None, None, None)
        .await
        .unwrap();
    session.lock().await.id = Some(id);
    let stream: shuvarie_llm::StreamStream = Box::pin(futures_util::stream::iter(vec![
        main_tool_start("edit_file", "c1"),
        main_tool_result("edit_file", "c1"),
        StreamItem::Done {
            text: "done".into(),
            usage: TokenUsage::default(),
        },
    ]));
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, _stream_done_rx) = tokio::sync::mpsc::channel(1);
    let session_shared = session.clone();
    let turn_state_shared = turn_state.clone();
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state_shared,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });
    while let Some(event) = event_rx.recv().await {
        if matches!(event, Event::StreamDone { .. }) {
            break;
        }
    }
    assert!(turn_state.lock().await.pending_tools.is_empty());
    let guard = session.lock().await;
    assert_eq!(guard.tool_records.len(), 1);
    assert!(!guard.tool_records[0].killed);
}

/// One call the model emitted, as the gate sees it.
fn gate_call(call_id: &str) -> QueuedCall {
    QueuedCall {
        call_id: call_id.into(),
        name: "read_file".into(),
        parent: None,
    }
}

/// rig emits a whole batch's calls at once: only the first `concurrency` of them
/// run, and each freed slot starts the next one in call order.
#[test]
fn the_gate_queues_calls_past_the_batch_concurrency() {
    let mut gate = ToolGate::new(2);
    assert!(gate.start(ToolBatch::Manager, gate_call("c1")));
    assert!(gate.start(ToolBatch::Manager, gate_call("c2")));
    assert!(!gate.start(ToolBatch::Manager, gate_call("c3")));
    assert!(!gate.start(ToolBatch::Manager, gate_call("c4")));

    // c1 settles: c3 — the front of the queue — takes its slot, not c4.
    let promoted = gate.settle(ToolBatch::Manager, "c1").expect("c3 waits");
    assert_eq!(promoted.call_id, "c3");
    let promoted = gate.settle(ToolBatch::Manager, "c2").expect("c4 waits");
    assert_eq!(promoted.call_id, "c4");
    // Both slots are taken again, so nothing else waits.
    assert!(gate.settle(ToolBatch::Manager, "c3").is_none());
    assert!(gate.settle(ToolBatch::Manager, "c4").is_none());
    assert!(gate.batches.is_empty(), "the drained batch is forgotten");
}

/// The next assistant message's batch starts from empty slots: a call left over
/// from the previous one must not keep it short.
#[test]
fn the_gate_starts_the_next_batch_from_empty_slots() {
    let mut gate = ToolGate::new(1);
    assert!(gate.start(ToolBatch::Manager, gate_call("c1")));
    assert!(!gate.start(ToolBatch::Manager, gate_call("c2")));
    assert!(gate.settle(ToolBatch::Manager, "c1").is_some());
    assert!(gate.settle(ToolBatch::Manager, "c2").is_none());
    // A fresh batch (the next model turn's tools) runs its first call.
    assert!(gate.start(ToolBatch::Manager, gate_call("c3")));
}

/// A call that never ran — dropped because a sibling failed the batch fast —
/// settles without freeing a slot, and cannot wedge the calls behind it.
#[test]
fn the_gate_settles_a_call_that_never_ran() {
    let mut gate = ToolGate::new(1);
    assert!(gate.start(ToolBatch::Manager, gate_call("c1")));
    assert!(!gate.start(ToolBatch::Manager, gate_call("c2")));
    // c2 was dropped without running: it holds no slot, so settling it starts
    // nothing — c1 still owns the only one.
    assert!(gate.settle(ToolBatch::Manager, "c2").is_none());
    assert!(gate.settle(ToolBatch::Manager, "c1").is_none());
    assert!(gate.batches.is_empty(), "the drained batch is forgotten");
}

/// A subagent's inner calls form their own batch (rig runs them sequentially),
/// and a `subagent` spawn of the manager spends from the manager batch's slots.
#[test]
fn the_gate_keeps_batches_apart() {
    let mut gate = ToolGate::new(1);
    assert!(gate.start(ToolBatch::Manager, gate_call("m1")));
    assert!(!gate.start(ToolBatch::Manager, gate_call("m2")));
    // The subagent's own batch is unaffected by the manager's full slot, and
    // sequential whatever the scene's concurrency: its second call waits.
    let mut inner = gate_call("w1");
    inner.parent = Some("spawn-7".into());
    let mut inner2 = gate_call("w2");
    inner2.parent = Some("spawn-7".into());
    assert!(gate.start(ToolBatch::Subagent("spawn-7".into()), inner));
    assert!(!gate.start(ToolBatch::Subagent("spawn-7".into()), inner2));
    // And the manager's queued call takes the manager's freed slot.
    let promoted = gate.settle(ToolBatch::Manager, "m1").expect("m2 waits");
    assert_eq!(promoted.call_id, "m2");
}

/// A batched assistant message announces every call up front: the calls past the
/// scene's `tool_concurrency` are announced waiting (their block opens without a
/// spinner) and are started, one per freed slot, when the call before them
/// settles.
#[tokio::test]
async fn batched_calls_are_announced_waiting_and_start_in_call_order() {
    let (session, mut event_rx, mut done_rx) = spawn_preempt_stream(
        vec![
            main_tool_start("read_file", "c1"),
            main_tool_start("read_file", "c2"),
            main_tool_start("read_file", "c3"),
            main_tool_result("read_file", "c1"),
            main_tool_result("read_file", "c2"),
            main_tool_result("read_file", "c3"),
            StreamItem::Done {
                text: "done".into(),
                usage: TokenUsage::default(),
            },
        ],
        SteerSignal::default(),
        DenyCut::default(),
        1,
    )
    .await;

    let mut log = Vec::new();
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::ToolStarted {
                call_id, waiting, ..
            } => log.push(if waiting {
                format!("wait {call_id}")
            } else {
                format!("run {call_id}")
            }),
            Event::ToolRunning { call_id, .. } => log.push(format!("run {call_id}")),
            Event::ToolFinished { call_id, .. } => log.push(format!("done {call_id}")),
            Event::StreamDone { .. } => break,
            _ => {}
        }
    }
    assert_eq!(
        log,
        [
            "run c1", "wait c2", "wait c3", "done c1", "run c2", "done c2", "run c3", "done c3"
        ],
        "one call runs at a time, queued ones start in call order"
    );
    drop(session);
    assert!(done_rx.try_recv().is_ok(), "the turn still settles");
}

/// A `subagent` spawn is a dynamic tool of the manager's batch: with the slot
/// taken it is announced waiting like any other call, and the promotion names
/// it plainly, so the UI's subagent block leaves its queued state.
#[tokio::test]
async fn a_queued_subagent_spawn_is_promoted_plainly() {
    let (_session, mut event_rx, mut done_rx) = spawn_preempt_stream(
        vec![
            main_tool_start("read_file", "c1"),
            subagent_start("w1"),
            main_tool_result("read_file", "c1"),
            subagent_result("w1"),
            StreamItem::Done {
                text: "done".into(),
                usage: TokenUsage::default(),
            },
        ],
        SteerSignal::default(),
        DenyCut::default(),
        1,
    )
    .await;

    let mut waiting = None;
    let mut promoted = None;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::SubagentStarted {
                call_id,
                waiting: queued,
                ..
            } => waiting = Some((call_id, queued)),
            Event::ToolRunning {
                call_id, parent, ..
            } => promoted = Some((call_id, parent)),
            Event::StreamDone { .. } => break,
            _ => {}
        }
    }
    assert_eq!(
        waiting,
        Some(("w1".to_string(), true)),
        "the spawn waits behind the running tool"
    );
    assert_eq!(
        promoted,
        Some(("w1".to_string(), None)),
        "the promotion names the spawn's own call"
    );
    assert!(done_rx.try_recv().is_ok());
}

/// The commit path reports the turn's metadata just before its terminal event
/// and records it both on the reply row and in the session's per-turn map, so
/// a reloaded turn wears the same footer a live one did.
#[tokio::test]
async fn committed_turn_reports_and_persists_its_meta() {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("timing", None, None, None)
        .await
        .unwrap();
    {
        let mut guard = session.lock().await;
        guard.id = Some(id);
        guard.push_user("go");
        guard.leaf_id = Some(
            store
                .append_message(id, None, shuvarie_llm::Role::User, "go")
                .await
                .unwrap()
                .id,
        );
    }
    let stream: shuvarie_llm::StreamStream = Box::pin(futures_util::stream::iter(vec![
        StreamItem::Delta {
            text: "done".into(),
            parent: None,
        },
        StreamItem::Done {
            text: "done".into(),
            usage: TokenUsage::default(),
        },
    ]));
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    // The spawned task owns the store; a clone shares the same database, so the
    // committed row can be read back here.
    let mut verify = store.clone();
    // The turn's attribution rides both the commit argument and the turn state
    // (the interrupted path reads the latter), like the spawn site wires it.
    let attribution = shuvarie_db::Attribution {
        model_code: Some("acme/model-x".into()),
        scene: Some("Plan".into()),
    };
    let turn_state = Arc::new(Mutex::new(TurnState {
        attribution: attribution.clone(),
        started: Some(std::time::Instant::now() - std::time::Duration::from_millis(1_500)),
        ..TurnState::default()
    }));
    let (stream_done_tx, _stream_done_rx) = tokio::sync::mpsc::channel(1);
    let session_shared = session.clone();
    let turn_state_shared = turn_state.clone();
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store,
            "ollama-model".into(),
            attribution,
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state_shared,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });

    let mut reported = None;
    let mut order: Vec<&'static str> = Vec::new();
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::TurnMeta { meta } => {
                order.push("meta");
                reported = Some(meta);
            }
            Event::StreamDone { .. } => {
                order.push("done");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        order,
        vec!["meta", "done"],
        "the metadata precedes the terminal event"
    );

    let meta = reported.expect("TurnMeta broadcast");
    assert_eq!(meta.model_code.as_deref(), Some("acme/model-x"));
    assert_eq!(meta.scene.as_deref(), Some("Plan"));
    let duration_ms = meta.duration_ms.expect("a measured duration");
    assert!(
        (1_500..30_000).contains(&duration_ms),
        "duration {duration_ms} covers the turn's clock"
    );

    let loaded = verify.load_session(id).await.unwrap();
    assert_eq!(loaded.messages[1].duration_ms, Some(duration_ms));
    assert_eq!(
        loaded.messages[1].model_code.as_deref(),
        Some("acme/model-x")
    );
    assert_eq!(loaded.messages[1].scene.as_deref(), Some("Plan"));
    assert_eq!(loaded.messages[0].duration_ms, None, "prompts stay untimed");

    let guard = session.lock().await;
    assert_eq!(
        guard.message_meta.get(&1).and_then(|m| m.duration_ms),
        Some(duration_ms)
    );
}

#[tokio::test]
async fn text_runs_seal_at_tool_gaps() {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let session = Arc::new(Mutex::new(Session::new()));
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("runs", None, None, None)
        .await
        .unwrap();
    {
        let mut guard = session.lock().await;
        guard.id = Some(id);
        guard.push_user("go");
    }
    store
        .append_message(id, None, shuvarie_llm::Role::User, "go")
        .await
        .unwrap();
    let stream: shuvarie_llm::StreamStream = Box::pin(futures_util::stream::iter(vec![
        StreamItem::Delta {
            text: "start".into(),
            parent: None,
        },
        main_tool_start("read_file", "c1"),
        main_tool_result("read_file", "c1"),
        StreamItem::Delta {
            text: "\n\nresumed".into(),
            parent: None,
        },
        StreamItem::Done {
            text: "start\n\nresumed".into(),
            usage: TokenUsage::default(),
        },
    ]));
    let worker_usage = Arc::new(std::sync::Mutex::new(TokenUsage::default()));
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    let (stream_done_tx, _stream_done_rx) = tokio::sync::mpsc::channel(1);
    let session_shared = session.clone();
    let turn_state_shared = turn_state.clone();
    let store_shared = store.clone();
    tokio::spawn(async move {
        stream_stream_to_events(
            stream,
            session_shared,
            client,
            None,
            store_shared,
            "ollama-model".into(),
            shuvarie_db::Attribution::default(),
            test_limits(20_000),
            worker_usage,
            None,
            event_tx,
            turn_state_shared,
            stream_done_tx,
            SteerSignal::default(),
            DenyCut::default(),
            1,
            None,
        )
        .await;
    });
    while let Some(event) = event_rx.recv().await {
        if matches!(event, Event::StreamDone { .. }) {
            break;
        }
    }
    let stored = store.load_session(id).await.unwrap();
    let assistant = &stored.messages[1];
    assert_eq!(assistant.content, "start\n\nresumed");
    assert_eq!(
        assistant.text_segments,
        vec![
            shuvarie_db::TextSegment {
                after_tool: 0,
                text: "start".into(),
            },
            shuvarie_db::TextSegment {
                after_tool: 1,
                text: "\n\nresumed".into(),
            },
        ],
        "the resumed run seals at the tool gap"
    );
    let guard = session.lock().await;
    assert_eq!(
        guard.text_segments.get(&1).map(Vec::as_slice),
        Some(assistant.text_segments.as_slice())
    );
}

/// Drive one turn attempt to its outcome over a fixed item list, with a store
/// and session shared across attempts (the client, channels and turn state are
/// per attempt, as in production).
async fn drive_turn_attempt(
    store: &Store,
    session: &Arc<Mutex<Session>>,
    items: Vec<StreamItem>,
    continuation: Option<Continuation>,
) -> StreamOutcome {
    let client =
        ProviderClient::build(ProviderKind::new(ProviderType::Ollama, None), None, None).unwrap();
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(64);
    let (stream_done_tx, mut stream_done_rx) = tokio::sync::mpsc::channel(1);
    stream_stream_to_events(
        Box::pin(futures_util::stream::iter(items)),
        session.clone(),
        client,
        None,
        store.clone(),
        "ollama-model".into(),
        shuvarie_db::Attribution::default(),
        test_limits(20_000),
        Arc::new(std::sync::Mutex::new(TokenUsage::default())),
        None,
        event_tx,
        Arc::new(Mutex::new(TurnState::default())),
        stream_done_tx,
        SteerSignal::default(),
        DenyCut::default(),
        1,
        continuation,
    )
    .await;
    stream_done_rx.recv().await.expect("outcome reported")
}

/// A retried attempt seeded with the interrupted reply row finishes that row:
/// the partial and the resumed run end up in one committed reply — the row a
/// turn that never failed would have written — with its interrupted marker
/// cleared and its calls kept once.
#[tokio::test]
async fn resumed_attempt_finishes_the_interrupted_reply_row() {
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("resume", None, None, None)
        .await
        .unwrap();
    let prompt = store
        .append_message(id, None, shuvarie_llm::Role::User, "go")
        .await
        .unwrap();
    let partial = store
        .append_assistant_message(
            id,
            Some(prompt.id),
            "start",
            &[],
            &[shuvarie_db::TextSegment {
                after_tool: 0,
                text: "start".into(),
            }],
            true,
            TokenUsage::default(),
            0.0,
            &TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    store
        .append_tool_call(
            id,
            partial.id,
            0,
            "read_file",
            "{}",
            "content",
            "",
            true,
            false,
            None,
            "",
            None,
            None,
            5,
            "",
        )
        .await
        .unwrap();

    let session = Arc::new(Mutex::new(Session::from_stored(
        store.load_session(id).await.unwrap(),
    )));
    let continuation = session
        .lock()
        .await
        .resume_continuation()
        .expect("the partial reply row is continued");
    assert_eq!(continuation.message_id, partial.id);
    assert_eq!(continuation.tool_records.len(), 1);

    // The first retry drops again after streaming some text: the partial row
    // keeps growing instead of a second partial appearing under it.
    let outcome = drive_turn_attempt(
        &store,
        &session,
        vec![
            StreamItem::Delta {
                text: "first".into(),
                parent: None,
            },
            StreamItem::Error {
                message: "dropped again".into(),
                reason: "Connection reset".into(),
            },
        ],
        Some(continuation),
    )
    .await;
    assert_eq!(
        outcome,
        StreamOutcome::RetryableFailure {
            reason: "Connection reset".into(),
            message: "dropped again".into(),
            progressed: true,
        }
    );
    let stored = store.load_session(id).await.unwrap();
    assert_eq!(
        stored.messages.len(),
        2,
        "the failed retry did not append a second partial reply"
    );
    let partial_after_failure = &stored.messages[1];
    assert_eq!(partial_after_failure.id, partial.id);
    assert!(partial_after_failure.interrupted);
    assert_eq!(partial_after_failure.content, "start\n\nfirst");

    // The next retry resumes the reloaded session (as the run loop does after
    // a failure) and finishes the turn.
    *session.lock().await = Session::from_stored(stored);
    let continuation = session
        .lock()
        .await
        .resume_continuation()
        .expect("the grown partial reply row is continued");
    let outcome = drive_turn_attempt(
        &store,
        &session,
        vec![
            StreamItem::Delta {
                text: "second".into(),
                parent: None,
            },
            main_tool_start("grep", "c2"),
            main_tool_result("grep", "c2"),
            StreamItem::Delta {
                text: "\n\ndone".into(),
                parent: None,
            },
            StreamItem::Done {
                text: "second\n\ndone".into(),
                usage: TokenUsage::default(),
            },
        ],
        Some(continuation),
    )
    .await;
    assert_eq!(outcome, StreamOutcome::Finished);

    let stored = store.load_session(id).await.unwrap();
    assert_eq!(
        stored.messages.len(),
        2,
        "one prompt and one reply: the retries did not append a second reply"
    );
    let reply = &stored.messages[1];
    assert_eq!(reply.id, partial.id, "the partial row is the reply row");
    assert!(
        !reply.interrupted,
        "the successful retry clears the interrupted marker"
    );
    assert_eq!(reply.content, "start\n\nfirst\n\nsecond\n\ndone");
    assert_eq!(
        reply.text_segments,
        vec![
            shuvarie_db::TextSegment {
                after_tool: 0,
                text: "start".into(),
            },
            shuvarie_db::TextSegment {
                after_tool: 1,
                text: "\n\nfirst\n\nsecond".into(),
            },
            shuvarie_db::TextSegment {
                after_tool: 2,
                text: "\n\ndone".into(),
            },
        ],
        "each resumed run starts a new paragraph after the text it continues"
    );
    let calls: Vec<_> = stored
        .tool_calls
        .iter()
        .filter(|call| call.message_id == partial.id)
        .collect();
    assert_eq!(calls.len(), 2, "the partial's call plus the resumed one");
    assert_eq!(
        calls[0].name, "read_file",
        "the partial's call is kept once"
    );
    assert_eq!(
        calls[1].name, "grep",
        "the resumed call continues the row's calls"
    );
    assert_eq!(calls[1].seq, 1, "the resumed call takes the next ordinal");

    let guard = session.lock().await;
    assert_eq!(guard.messages.len(), 2, "no second reply in memory either");
    assert_eq!(
        guard.messages[1].content,
        "start\n\nfirst\n\nsecond\n\ndone"
    );
    assert!(
        !guard.interrupted.get(&1).copied().unwrap_or(false),
        "the interrupted marker is cleared in memory"
    );
    assert_eq!(guard.tool_records.len(), 2, "the calls are not duplicated");
}

async fn chain_session() -> (Store, uuid::Uuid, Vec<u64>) {
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("fork", None, None, None)
        .await
        .unwrap();
    let user = store
        .append_message(sid, None, shuvarie_llm::Role::User, "one")
        .await
        .unwrap();
    let a1 = store
        .append_message(sid, Some(user.id), shuvarie_llm::Role::Assistant, "r1")
        .await
        .unwrap();
    let u2 = store
        .append_message(sid, Some(a1.id), shuvarie_llm::Role::User, "two")
        .await
        .unwrap();
    let a2 = store
        .append_message(sid, Some(u2.id), shuvarie_llm::Role::Assistant, "r2")
        .await
        .unwrap();
    store.set_active_leaf(sid, Some(a2.id)).await.unwrap();
    (store, sid, vec![user.id, a1.id, u2.id, a2.id])
}

#[tokio::test]
async fn fork_session_undo_forks_before_the_last_user_prompt() {
    let (mut store, sid, ids) = chain_session().await;
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let prompt = fork_session(
        &mut store,
        sid,
        None,
        false,
        false,
        None,
        test_limits(20_000),
        &event_tx,
    )
    .await
    .unwrap();
    assert_eq!(prompt.as_deref(), Some("two"), "the prompt is recalled");

    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(stored.leaf_id, Some(ids[1]), "the tip walks back to a1");
    assert_eq!(
        stored.messages.len(),
        4,
        "forking keeps every row in the tree"
    );
}

#[tokio::test]
async fn fork_session_at_an_assistant_node_forks_before_it() {
    let (mut store, sid, ids) = chain_session().await;
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let prompt = fork_session(
        &mut store,
        sid,
        Some(ids[1]),
        false,
        false,
        None,
        test_limits(20_000),
        &event_tx,
    )
    .await
    .unwrap();
    assert_eq!(prompt.as_deref(), Some("r1"), "the reply is recalled");
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(ids[0]),
        "the tip walks back before the reply"
    );
}

#[tokio::test]
async fn fork_session_at_a_user_node_forks_before_it() {
    let (mut store, sid, ids) = chain_session().await;
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let prompt = fork_session(
        &mut store,
        sid,
        Some(ids[2]),
        false,
        false,
        None,
        test_limits(20_000),
        &event_tx,
    )
    .await
    .unwrap();
    assert_eq!(prompt.as_deref(), Some("two"), "the prompt is recalled");
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(ids[1]),
        "the tip walks back before the prompt"
    );
}

#[tokio::test]
async fn fork_session_at_the_root_prompt_starts_over() {
    let (mut store, sid, ids) = chain_session().await;
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let prompt = fork_session(
        &mut store,
        sid,
        Some(ids[0]),
        false,
        false,
        None,
        test_limits(20_000),
        &event_tx,
    )
    .await
    .unwrap();
    assert_eq!(prompt.as_deref(), Some("one"));
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(shuvarie_db::EMPTY_LEAF),
        "the active path is empty again"
    );
    assert_eq!(stored.messages.len(), 4, "every row stays in the tree");

    let loaded = Session::from_stored(store.load_session(sid).await.unwrap());
    assert!(
        loaded.messages.is_empty(),
        "a reload of a cleared path shows an empty chat"
    );
    assert_eq!(loaded.leaf_id, None);
}

#[tokio::test]
async fn fork_session_at_a_summary_node_walks_to_it() {
    let (mut store, sid, ids) = chain_session().await;
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);
    let summary = store
        .append_summary(sid, Some(ids[1]), "the talk so far")
        .await
        .unwrap();

    let prompt = fork_session(
        &mut store,
        sid,
        Some(summary.id),
        false,
        false,
        None,
        test_limits(20_000),
        &event_tx,
    )
    .await
    .unwrap();
    assert_eq!(prompt, None, "summary markers carry no recall");
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(stored.leaf_id, Some(summary.id));
}

#[tokio::test]
async fn fork_session_after_a_turn_walks_to_the_reply() {
    let (mut store, sid, ids) = chain_session().await;
    store
        .append_tool_call(
            sid,
            ids[1],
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
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let prompt = fork_session(
        &mut store,
        sid,
        Some(ids[1]),
        false,
        true,
        None,
        test_limits(20_000),
        &event_tx,
    )
    .await
    .unwrap();
    assert_eq!(prompt, None, "walk-to forks recall nothing");
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(ids[1]),
        "the tip walks to the reply itself"
    );

    let loaded = Session::from_stored(store.load_session(sid).await.unwrap());
    assert_eq!(
        loaded.messages.len(),
        2,
        "the path keeps the prompt and the reply"
    );
    assert_eq!(
        loaded.tool_records.len(),
        1,
        "the reply's tool calls stay on the path"
    );
}

#[tokio::test]
async fn fork_session_without_summarizer_errors_on_summarize() {
    let (mut store, sid, ids) = chain_session().await;
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let err = fork_session(
        &mut store,
        sid,
        Some(ids[2]),
        true,
        false,
        None,
        test_limits(20_000),
        &event_tx,
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("without an active provider"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn fork_session_undo_on_a_root_only_session_starts_over() {
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("solo", None, None, None)
        .await
        .unwrap();
    store
        .append_message(sid, None, shuvarie_llm::Role::User, "only")
        .await
        .unwrap();
    let (event_tx, _event_rx) = tokio::sync::mpsc::channel::<Event>(8);

    let prompt = fork_session(
        &mut store,
        sid,
        None,
        false,
        false,
        None,
        test_limits(20_000),
        &event_tx,
    )
    .await
    .unwrap();
    assert_eq!(prompt.as_deref(), Some("only"));
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(shuvarie_db::EMPTY_LEAF),
        "the active path is empty again"
    );
    assert_eq!(stored.messages.len(), 1, "the root prompt survives");

    let loaded = Session::from_stored(store.load_session(sid).await.unwrap());
    assert!(
        loaded.messages.is_empty(),
        "a reload of a cleared path shows an empty chat"
    );

    let restart = store
        .append_message(sid, None, shuvarie_llm::Role::User, "again")
        .await
        .unwrap();
    let loaded = Session::from_stored(store.load_session(sid).await.unwrap());
    assert_eq!(
        loaded.messages.len(),
        1,
        "a turn after the undo starts a fresh root prompt"
    );
    assert_eq!(loaded.messages[0].content, "again");
    assert_eq!(loaded.leaf_id, Some(restart.id));
}

#[tokio::test]
async fn delete_branch_on_the_active_path_rewinds_to_the_parent() {
    let (mut store, sid, ids) = chain_session().await;
    let rewound = delete_branch(&mut store, sid, ids[2]).await.unwrap();
    assert_eq!(
        rewound,
        Some(true),
        "the deleted node sits on the active path"
    );
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(ids[1]),
        "the path rewinds to the deleted node's parent"
    );
    assert_eq!(stored.messages.len(), 2, "the subtree goes with the node");

    let loaded = Session::from_stored(store.load_session(sid).await.unwrap());
    assert_eq!(loaded.leaf_id, Some(ids[1]));
    assert_eq!(
        loaded.messages.len(),
        2,
        "the chat keeps the surviving path"
    );
}

#[tokio::test]
async fn delete_branch_at_the_root_empties_the_active_path() {
    let (mut store, sid, ids) = chain_session().await;
    let rewound = delete_branch(&mut store, sid, ids[0]).await.unwrap();
    assert_eq!(rewound, Some(true));
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(shuvarie_db::EMPTY_LEAF),
        "a root has no parent to rewind to: the path is cleared"
    );
    assert!(stored.messages.is_empty());
}

#[tokio::test]
async fn delete_branch_off_the_active_path_keeps_the_leaf() {
    let (mut store, sid, ids) = chain_session().await;
    let sibling = store
        .append_message(sid, Some(ids[1]), shuvarie_llm::Role::User, "sibling")
        .await
        .unwrap();
    // Appending moved the leaf onto the sibling branch; walk back to the
    // chain's own tail so the sibling sits off the active path.
    store.set_active_leaf(sid, Some(ids[3])).await.unwrap();

    let rewound = delete_branch(&mut store, sid, sibling.id).await.unwrap();
    assert_eq!(
        rewound,
        Some(false),
        "the deleted subtree held no active path node"
    );
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(stored.leaf_id, Some(ids[3]), "the active path is untouched");
    assert_eq!(stored.messages.len(), 4, "only the sibling branch went");
}

#[tokio::test]
async fn delete_branch_of_an_unknown_node_is_a_no_op() {
    let (mut store, sid, ids) = chain_session().await;
    let rewound = delete_branch(&mut store, sid, ids[3] + 1_000)
        .await
        .unwrap();
    assert_eq!(rewound, None, "a stale node has nothing to delete");
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(stored.messages.len(), 4, "nothing is deleted");
    assert_eq!(stored.leaf_id, Some(ids[3]));
}

#[tokio::test]
async fn shell_chunks_resolve_to_their_own_concurrent_calls() {
    // One subagent runs two `run_shell` calls: each streamed chunk resolves
    // against the pending calls' args and must carry its own call id. A
    // chunk arriving after its call settled (no pending candidate left)
    // resolves to `None`.
    let items = vec![
        subagent_start("w1"),
        StreamItem::ToolStart {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "cargo test" }),
            parent: Some("w1".into()),
            call_id: "s1".into(),
        },
        StreamItem::ToolStart {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "cargo clippy" }),
            parent: Some("w1".into()),
            call_id: "s2".into(),
        },
        StreamItem::ShellOutput {
            parent: Some("w1".into()),
            command: "cargo clippy".into(),
            stdout: "clippy tail".into(),
            stderr: String::new(),
        },
        StreamItem::ShellOutput {
            parent: Some("w1".into()),
            command: "cargo test".into(),
            stdout: "test tail".into(),
            stderr: String::new(),
        },
        StreamItem::ToolResult {
            name: "run_shell".into(),
            output: "exit 0\ntest tail".into(),
            ok: true,
            parent: Some("w1".into()),
            file_change: None,
            streams: None,
            call_id: "s1".into(),
        },
        StreamItem::ShellOutput {
            parent: Some("w1".into()),
            command: "cargo test".into(),
            stdout: "straggler".into(),
            stderr: String::new(),
        },
        subagent_result("w1"),
        StreamItem::Done {
            text: "done".into(),
            usage: TokenUsage::default(),
        },
    ];
    let (_session, mut event_rx, mut done_rx) =
        spawn_preempt_stream(items, SteerSignal::default(), DenyCut::default(), 1).await;

    let mut chunks: Vec<(Option<String>, Option<String>, String)> = Vec::new();
    while let Some(event) = event_rx.recv().await {
        if let Event::ToolOutput {
            parent,
            call_id,
            stdout,
            ..
        } = event
        {
            chunks.push((parent, call_id, stdout));
        }
    }
    assert_eq!(
        done_rx.recv().await,
        Some(StreamOutcome::Finished),
        "the turn completes normally"
    );
    assert_eq!(
        chunks,
        vec![
            (Some("w1".into()), Some("s2".into()), "clippy tail".into()),
            (Some("w1".into()), Some("s1".into()), "test tail".into()),
            (Some("w1".into()), None, "straggler".into()),
        ],
        "each chunk routes to its own call; the settled call's chunk is unresolved"
    );
}

#[tokio::test]
async fn ambiguous_shell_chunk_stays_unresolved() {
    // Two concurrent calls running the identical command cannot be told
    // apart: the chunk resolves to `None` instead of guessing.
    let items = vec![
        subagent_start("w1"),
        StreamItem::ToolStart {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "cargo test" }),
            parent: Some("w1".into()),
            call_id: "s1".into(),
        },
        StreamItem::ToolStart {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "cargo test" }),
            parent: Some("w1".into()),
            call_id: "s2".into(),
        },
        StreamItem::ShellOutput {
            parent: Some("w1".into()),
            command: "cargo test".into(),
            stdout: "tail".into(),
            stderr: String::new(),
        },
        StreamItem::Done {
            text: "done".into(),
            usage: TokenUsage::default(),
        },
    ];
    let (_session, mut event_rx, _done_rx) =
        spawn_preempt_stream(items, SteerSignal::default(), DenyCut::default(), 1).await;

    while let Some(event) = event_rx.recv().await {
        if let Event::ToolOutput { call_id, .. } = event {
            assert_eq!(call_id, None, "identical commands stay ambiguous");
        }
    }
}

#[tokio::test]
async fn merged_turn_channels_follow_their_tool_start() {
    // The shell sub-stream polls after the LLM stream, so a call's ToolStart
    // event precedes its own chunk even when both are ready at the same poll —
    // the block the chunk streams into exists by then.
    let (chunk_tx, chunk_rx) = tokio::sync::mpsc::channel::<crate::tools::ShellChunk>(4);
    let _ = chunk_tx
        .send(crate::tools::ShellChunk {
            parent: Some("w1".into()),
            command: "cargo test".into(),
            stdout: "tail".into(),
            stderr: String::new(),
        })
        .await;
    drop(chunk_tx);
    let llm: shuvarie_llm::StreamStream =
        Box::pin(futures_util::stream::iter(vec![StreamItem::ToolStart {
            name: "run_shell".into(),
            args: serde_json::json!({ "command": "cargo test" }),
            parent: Some("w1".into()),
            call_id: "s1".into(),
        }]));
    // No file change is streamed: drop the sender so the change sub-stream
    // ends and `select_all` can finish once the other channels drain.
    let (change_tx, change_rx) = tokio::sync::mpsc::channel::<crate::tools::ToolProgressChunk>(4);
    drop(change_tx);
    let merged = merge_turn_channels(llm, chunk_rx, change_rx);

    let mut items = Vec::new();
    let mut merged = merged;
    while let Some(item) = merged.next().await {
        items.push(item);
    }
    assert_eq!(
        items.len(),
        2,
        "the side stream ends after its sender drops"
    );
    assert!(
        matches!(&items[0], StreamItem::ToolStart { call_id, .. } if call_id == "s1"),
        "the ToolStart is polled first: {items:?}"
    );
    assert!(
        matches!(&items[1], StreamItem::ShellOutput { command, .. } if command == "cargo test"),
        "the chunk follows: {items:?}"
    );
}

/// A minimal `CoreCtx` for driving run-loop helpers directly: default
/// config, and no active provider so a replay inside `resume_last_turn`
/// deterministically stops at the "no active provider" guard instead of
/// touching the network. Returns the event receiver the test can inspect.
async fn resume_ctx(store: Store, session: Session) -> (CoreCtx, Receiver<Event>) {
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<Event>(16);
    let (stream_done_tx, _stream_done_rx) = tokio::sync::mpsc::channel(4);
    let (question_tx, _question_rx) = tokio::sync::mpsc::channel(8);
    let (passphrase_tx, _passphrase_rx) = tokio::sync::mpsc::channel(8);
    let config = shuvarie_config::Config::default();
    let manager_turns = config.agent.effective_max_turns();
    let worker_turns = config.agent.effective_worker_max_turns();
    let max_output_chars = config.context.tool_output_max_chars;
    let max_output_bytes = config.context.tool_output_max_bytes;
    let lsp_config = crate::lsp_manager::lsp_config_from_repr(&config.lsp);
    let shell = crate::shell::resolve(config.shell.path.as_deref()).shell;
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let ctx = CoreCtx {
        store,
        connections: Connections::default(),
        clients: HashMap::new(),
        embedding_setup: None,
        lsp: Arc::new(tokio::sync::Mutex::new(shuvarie_lsp::LspManager::new(
            workspace_root.clone(),
            lsp_config.enabled,
            lsp_config.resolve(),
        ))),
        mcp: crate::mcp_manager::mcp_manager(&config.tools.mcp),
        active_stream: None,
        flow: None,
        side_runs: HashMap::new(),
        turn_state: None,
        turn_started: None,
        event_tx,
        stream_done_tx,
        question_tx,
        passphrase_tx,
        access: crate::test_util::access(),
        decisions: std::sync::Arc::new(crate::decisions::Decisions::build(
            &config,
            &Connections::default(),
        )),
        config,
        trust: shuvarie_config::TrustGrants::none(),
        project_root: workspace_root.clone(),
        workspace_root,
        worktree: None,
        shell,
        context_announced: false,
        skills: crate::skills::Skills::default(),
        session: Some(Arc::new(tokio::sync::Mutex::new(session))),
        locked_session: None,
        manager_turns,
        worker_turns,
        max_output_chars,
        max_output_bytes,
        codemode_store: std::sync::Arc::new(shuvarie_codemode::Store::new()),
        steer: SteerSignal::default(),
        goal: crate::goal::SharedGoal::new(),
        headless: false,
        scenes: shuvarie_config::Config::default().scenes,
    };
    (ctx, event_rx)
}

/// The persisted state a failed turn leaves behind: the user prompt with an
/// interrupted partial reply (text streamed and a tool call executed before
/// the connection broke) as the active tip.
async fn failed_turn_state() -> (Store, uuid::Uuid, shuvarie_db::StoredMessage) {
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("retry", None, None, None)
        .await
        .unwrap();
    let prompt = store
        .append_message(sid, None, shuvarie_llm::Role::User, "hi")
        .await
        .unwrap();
    let partial = store
        .append_assistant_message(
            sid,
            Some(prompt.id),
            "partial",
            &[],
            &[],
            true,
            TokenUsage::default(),
            0.0,
            &TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    // The tool call never returned: it ran before the error and was cut off.
    store
        .append_tool_call(
            sid,
            partial.id,
            0,
            "read_file",
            "{}",
            "",
            "",
            true,
            true,
            None,
            "",
            None,
            None,
            0,
            "",
        )
        .await
        .unwrap();
    // `append_assistant_message` already pointed the leaf at the partial row.
    let stored = store.load_session(sid).await.unwrap();
    assert_eq!(stored.leaf_id, Some(partial.id));
    (store, sid, partial)
}

/// Codemode is offered by default, and `disabled "auto"` narrows it to the
/// turn's configured sources: the tool is then offered exactly when a script
/// would have a configured tool to orchestrate. `disabled #true` ignores the
/// roster and rules it out.
#[tokio::test]
async fn codemode_is_offered_by_default_and_auto_narrows_it() {
    let store = Store::open_in_memory().await.unwrap();
    let (mut ctx, _rx) = resume_ctx(store, Session::new()).await;

    assert_eq!(
        ctx.config.codemode.enabled,
        shuvarie_config::CodemodeEnabled::On,
        "the shipping default"
    );
    assert!(
        ctx.codemode_wiring(false).is_some(),
        "the default offers the tool whether or not a source is configured"
    );
    let wiring = ctx.codemode_wiring(false).expect("offered by default");
    // The default mode is the split that pays for itself.
    assert_eq!(wiring.mode, crate::tools::codemode::Mode::DeclareBuiltin);

    ctx.config.codemode.enabled = shuvarie_config::CodemodeEnabled::Auto;
    assert!(
        ctx.codemode_wiring(false).is_none(),
        "auto needs a configured tool to orchestrate"
    );
    assert!(
        ctx.codemode_wiring(true).is_some(),
        "a configured tool satisfies auto"
    );

    ctx.config.codemode.enabled = shuvarie_config::CodemodeEnabled::Off;
    assert!(
        ctx.codemode_wiring(true).is_none(),
        "`disabled #true` ignores the roster"
    );
}

#[tokio::test]
async fn turn_retry_resume_keeps_the_interrupted_partial_branch() {
    // A connection error mid-turn must not destroy the history after the
    // last user prompt: the retry starts at the final branch node — the
    // leaf stays at the interrupted partial reply — so the partial (and its
    // tool call) remain on the active path, and the retried attempt
    // continues the same branch under it instead of forking away.
    let (mut store, sid, partial) = failed_turn_state().await;
    let session = Session::from_stored(store.load_session(sid).await.unwrap());
    assert_eq!(session.messages.len(), 2, "path counts the partial too");
    let (mut ctx, mut event_rx) = resume_ctx(store, session).await;

    ctx.resume_last_turn(ResumeMode::TurnRetry).await;

    let stored = ctx.store.load_session(sid).await.unwrap();
    // The partial reply and its tool calls survive on the active path.
    let kept = stored
        .messages
        .iter()
        .find(|m| m.id == partial.id)
        .expect("the partial reply row is kept");
    assert_eq!(kept.content, "partial");
    assert!(
        kept.interrupted,
        "the kept partial stays marked interrupted"
    );
    assert!(
        stored
            .tool_calls
            .iter()
            .any(|tc| tc.message_id == partial.id),
        "the tool calls of the partial branch survive"
    );
    // The resume never moves the leaf: the retried attempt attaches its own
    // output in the same branch, after the partial.
    assert_eq!(stored.leaf_id, Some(partial.id));

    // The reloaded in-memory path keeps the partial: the retried request is
    // the resume `last_turn_resume` builds (the whole path, the interrupted
    // partial included) while the partial stays part of the conversation.
    let guard = ctx.session.as_ref().unwrap().lock().await;
    assert_eq!(
        guard
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        vec!["hi", "partial"],
        "the partial stays on the active path for the retry"
    );
    assert!(
        guard.last_assistant_interrupted(),
        "the partial's interrupted marker survives the reload"
    );
    assert_eq!(
        guard.tool_records.len(),
        1,
        "the partial's tool call is on the active path"
    );
    // A turn retry continues the interrupted row instead of starting a second
    // reply under it; the pane keeps its in-flight turn (no reload). The
    // request appends nothing: the partial's last message — the tool results
    // answering its cut-off call — is re-sent as the prompt itself.
    let request = ResumePlan::of(&guard).expect("a turn to resume");
    assert_eq!(
        request.prompt.role,
        shuvarie_llm::Role::User,
        "the path ends on the tool results, so the prompt is that user message"
    );
    assert_eq!(
        request
            .prompt
            .tool_results
            .iter()
            .map(|result| result.name.as_str())
            .collect::<Vec<_>>(),
        vec!["read_file"],
        "the cut-off call's result is what the model continues from"
    );
    let continuation = request.continuation.expect("the partial is continued");
    assert_eq!(continuation.message_id, partial.id);
    assert_eq!(continuation.seq, 1);
    assert!(
        !continuation.prefilled,
        "a tool-result prompt opens a new run after the tool gap"
    );
    assert_eq!(
        continuation.text_segments,
        vec![shuvarie_db::TextSegment {
            after_tool: 0,
            text: "partial".into(),
        }],
        "the row's content stands in for its runs"
    );
    assert_eq!(continuation.tool_records.len(), 1);
    assert!(
        request.prior.iter().any(|m| m.content == "partial"),
        "the partial's text rides the history"
    );
    drop(guard);

    // No pane reload for a retry — the resumed attempt appends to the pane's
    // in-flight turn — and the replay attempt hits the harness's
    // no-active-provider guard (no network).
    let first = event_rx.recv().await.expect("replay guard error");
    assert!(
        matches!(first, Event::StreamError { ref error } if error == "no active provider"),
        "unexpected event: {first:?}"
    );
}

#[tokio::test]
async fn retryable_failure_records_a_cut_off_tool_call() {
    // A connection that drops while a tool runs must leave the call on the
    // reply row as a killed record: the reloaded request and the retried model
    // both continue from its result instead of reading a turn in which the call
    // never happened (and blindly re-issuing a side-effecting one).
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("retry", None, None, None)
        .await
        .unwrap();
    store
        .append_message(id, None, shuvarie_llm::Role::User, "go")
        .await
        .unwrap();
    let session = Arc::new(Mutex::new(Session::from_stored(
        store.load_session(id).await.unwrap(),
    )));

    let outcome = drive_turn_attempt(
        &store,
        &session,
        vec![
            main_tool_start("read_file", "c1"),
            StreamItem::Error {
                message: "boom".into(),
                reason: "Connection reset".into(),
            },
        ],
        None,
    )
    .await;
    assert!(matches!(outcome, StreamOutcome::RetryableFailure { .. }));

    let stored = store.load_session(id).await.unwrap();
    assert_eq!(stored.messages.len(), 2, "the reply row was created");
    let reply_id = stored.messages[1].id;
    assert!(
        stored.messages[1].interrupted,
        "the cut attempt stays interrupted"
    );
    let call = stored
        .tool_calls
        .iter()
        .find(|tc| tc.message_id == reply_id)
        .expect("the cut-off call is recorded");
    assert!(call.killed, "the call never returned");
    assert!(call.output.is_empty(), "a killed call has no output");

    // The reload rebuilds the request from that record: the resumed prompt is
    // the tool result answering the cut-off call, and the row is continued.
    let reloaded = Session::from_stored(stored);
    let request = ResumePlan::of(&reloaded).expect("a turn to resume");
    assert_eq!(request.prompt.role, shuvarie_llm::Role::User);
    assert_eq!(request.prompt.tool_results.len(), 1);
    assert_eq!(request.prompt.tool_results[0].name, "read_file");
    assert_eq!(
        request
            .continuation
            .expect("the row is continued")
            .message_id,
        reply_id
    );
}

#[tokio::test]
async fn cut_running_stream_leaves_a_finishing_turn_alone() {
    // A cancel racing the reply commit (or a compaction splice) must not abort
    // the task mid-sequence: the turn reports its own outcome instead.
    let store = Store::open_in_memory().await.unwrap();
    let (mut ctx, mut event_rx) = resume_ctx(store, Session::new()).await;
    let handle = tokio::spawn(std::future::pending::<()>()).abort_handle();
    ctx.active_stream = Some(handle);
    let turn_state = Arc::new(Mutex::new(TurnState::default()));
    turn_state.lock().await.finishing = true;
    ctx.turn_state = Some(turn_state);
    let mut questions = std::collections::HashMap::new();
    let mut permissions = std::collections::HashMap::new();
    let mut passphrases = std::collections::HashMap::new();

    let cut =
        cut_running_stream(&mut ctx, &mut questions, &mut permissions, &mut passphrases).await;

    assert!(!cut, "a finishing turn is not cut");
    assert!(
        ctx.active_stream.is_some(),
        "the handle is kept so the task can report"
    );
    assert!(
        event_rx.try_recv().is_err(),
        "no cancellation is surfaced while the task finishes"
    );
}

#[tokio::test]
async fn a_cooperative_cancel_persists_the_partial_as_interrupted() {
    // The run stopped at a hook boundary and reported `Cancelled`: the partial
    // reply is a turn the user cut, not a failed attempt, so no retry follows.
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("cancel", None, None, None)
        .await
        .unwrap();
    store
        .append_message(id, None, shuvarie_llm::Role::User, "go")
        .await
        .unwrap();
    let session = Arc::new(Mutex::new(Session::from_stored(
        store.load_session(id).await.unwrap(),
    )));

    let outcome = drive_turn_attempt(
        &store,
        &session,
        vec![
            StreamItem::Delta {
                text: "partial".into(),
                parent: None,
            },
            StreamItem::Cancelled {
                reason: "cancelled by the user".into(),
            },
        ],
        None,
    )
    .await;
    assert_eq!(outcome, StreamOutcome::Cancelled);

    let stored = store.load_session(id).await.unwrap();
    assert_eq!(stored.messages.len(), 2, "the partial reply was committed");
    let reply = &stored.messages[1];
    assert_eq!(reply.content, "partial");
    assert!(reply.interrupted, "a user cut marks the turn interrupted");
}

#[tokio::test]
async fn a_cut_worker_call_is_persisted_as_killed() {
    // A `subagent` spawn from the manager's batch is a call like any other: cut
    // off mid-run it leaves a killed record, so the reloaded turn keeps the
    // subagent block the live pane showed instead of losing it.
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("worker", None, None, None)
        .await
        .unwrap();
    store
        .append_message(id, None, shuvarie_llm::Role::User, "go")
        .await
        .unwrap();
    let session = Arc::new(Mutex::new(Session::from_stored(
        store.load_session(id).await.unwrap(),
    )));

    let outcome = drive_turn_attempt(
        &store,
        &session,
        vec![
            subagent_start("w1"),
            StreamItem::Cancelled {
                reason: "cancelled by the user".into(),
            },
        ],
        None,
    )
    .await;
    assert_eq!(outcome, StreamOutcome::Cancelled);

    let stored = store.load_session(id).await.unwrap();
    assert_eq!(stored.messages.len(), 2, "the reply row was created");
    let reply_id = stored.messages[1].id;
    assert!(stored.messages[1].interrupted);
    let call = stored
        .tool_calls
        .iter()
        .find(|tc| tc.message_id == reply_id)
        .expect("the cut worker call is recorded");
    assert_eq!(call.name, "subagent");
    assert!(call.killed, "the spawn never returned");
    assert!(
        call.args_json.contains("look around"),
        "the record keeps the call's arguments: {}",
        call.args_json
    );
    assert!(
        call.args_json.contains("Look around"),
        "the record keeps the spawn's title too: {}",
        call.args_json
    );
}

#[tokio::test]
async fn a_completed_worker_call_leaves_no_killed_record() {
    // The complement of the test above: a subagent that returned before the cut
    // is a completed call, so the interrupted row must not carry a phantom
    // killed record for it.
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("worker", None, None, None)
        .await
        .unwrap();
    store
        .append_message(id, None, shuvarie_llm::Role::User, "go")
        .await
        .unwrap();
    let session = Arc::new(Mutex::new(Session::from_stored(
        store.load_session(id).await.unwrap(),
    )));

    let outcome = drive_turn_attempt(
        &store,
        &session,
        vec![
            subagent_start("w1"),
            subagent_result("w1"),
            StreamItem::Delta {
                text: "partial".into(),
                parent: None,
            },
            StreamItem::Cancelled {
                reason: "cancelled by the user".into(),
            },
        ],
        None,
    )
    .await;
    assert_eq!(outcome, StreamOutcome::Cancelled);

    let stored = store.load_session(id).await.unwrap();
    assert_eq!(stored.messages.len(), 2, "the partial reply was committed");
    let reply_id = stored.messages[1].id;
    let calls: Vec<_> = stored
        .tool_calls
        .iter()
        .filter(|tc| tc.message_id == reply_id)
        .collect();
    assert_eq!(calls.len(), 1, "the returned spawn is persisted once");
    assert_eq!(calls[0].name, "subagent");
    assert!(
        !calls[0].killed,
        "the returned subagent call is not persisted as killed: {:?}",
        stored.tool_calls
    );
}

/// A subagent spawn's whole conversation rides the merged turn stream: its
/// inner text, reasoning and tool calls forward as events tagged with the
/// spawn's call id (never joining the main reply), and its record persists
/// with the transcript in order — one main-chat call, one tool_calls row.
#[tokio::test]
async fn subagent_inner_chat_forwards_and_persists_as_one_transcript() {
    let items = vec![
        subagent_start("w1"),
        StreamItem::Delta {
            text: "looking".into(),
            parent: Some("w1".into()),
        },
        StreamItem::Reasoning {
            text: "let me think".into(),
            parent: Some("w1".into()),
        },
        subagent_tool_start("w1", "t1"),
        subagent_tool_result("w1", "t1"),
        StreamItem::Delta {
            text: "found it".into(),
            parent: Some("w1".into()),
        },
        StreamItem::ToolResult {
            name: shuvarie_llm::SUBAGENT_TOOL_NAME.into(),
            output: "final report".into(),
            ok: true,
            parent: None,
            file_change: None,
            streams: None,
            call_id: "w1".into(),
        },
        StreamItem::Done {
            text: "done".into(),
            usage: TokenUsage::default(),
        },
    ];
    let (session, mut event_rx, mut done_rx) =
        spawn_preempt_stream(items, SteerSignal::default(), DenyCut::default(), 1).await;

    let mut inner_text = Vec::new();
    let mut inner_reasoning = Vec::new();
    let mut inner_tool_started = false;
    let mut inner_tool_finished = false;
    let mut subagent_finished = None;
    while let Some(event) = event_rx.recv().await {
        match event {
            Event::SubagentText { parent, text } if parent == "w1" => inner_text.push(text),
            Event::SubagentReasoning { parent, text } if parent == "w1" => {
                inner_reasoning.push(text)
            }
            Event::ToolStarted { parent, name, .. }
                if parent.as_deref() == Some("w1") && name == "grep" =>
            {
                inner_tool_started = true;
            }
            Event::ToolFinished { parent, name, .. }
                if parent.as_deref() == Some("w1") && name == "grep" =>
            {
                inner_tool_finished = true;
            }
            Event::SubagentFinished { ok, call_id, .. } if call_id == "w1" => {
                subagent_finished = Some(ok);
            }
            Event::StreamDone { .. } => {}
            _ => {}
        }
    }
    assert_eq!(
        inner_text,
        vec!["looking".to_string(), "found it".to_string()]
    );
    assert_eq!(inner_reasoning, vec!["let me think".to_string()]);
    assert!(inner_tool_started, "the inner tool call announced");
    assert!(inner_tool_finished, "the inner tool result arrived");
    assert_eq!(subagent_finished, Some(true));
    assert_eq!(
        done_rx.recv().await,
        Some(StreamOutcome::Finished),
        "the turn completes"
    );

    let guard = session.lock().await;
    assert_eq!(guard.messages.len(), 1, "one assistant reply");
    assert_eq!(
        guard.messages[0].content, "done",
        "the subagent's text never joins the main reply"
    );
    assert_eq!(guard.tool_records.len(), 1, "one main-chat call");
    let record = &guard.tool_records[0];
    assert_eq!(record.name, "subagent");
    assert_eq!(record.output, "final report");
    assert!(record.ok);
    assert!(
        matches!(
            record.transcript.as_slice(),
            [
                crate::tool_record::SubagentItem::Text { text: first },
                crate::tool_record::SubagentItem::Reasoning { text: thought, .. },
                crate::tool_record::SubagentItem::Tool { name, ok: true, output, .. },
                crate::tool_record::SubagentItem::Text { text: second },
            ] if first == "looking"
                && thought == "let me think"
                && name == "grep"
                && output == "found"
                && second == "found it"
        ),
        "the transcript keeps the inner chat in order: {:?}",
        record.transcript
    );
}

#[tokio::test]
async fn overflow_resume_continues_the_interrupted_row_past_the_summary() {
    // The auto-continue after an overflow reloads the compacted session and
    // resumes the interrupted turn. Compaction changed what the pane shows, not
    // which row the answer lands in: the resumed attempt fills the partial
    // reply row, so the turn cannot end with one sentence split across two
    // assistant rows.
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("overflow", None, None, None)
        .await
        .unwrap();
    let u1 = store
        .append_message(sid, None, shuvarie_llm::Role::User, "one")
        .await
        .unwrap();
    let a1 = store
        .append_assistant_message(
            sid,
            Some(u1.id),
            "r1",
            &[],
            &[],
            false,
            TokenUsage::default(),
            0.0,
            &TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    let summary = store
        .append_summary(sid, Some(a1.id), "summary of one")
        .await
        .unwrap();
    let u2 = store
        .append_message(sid, Some(summary.id), shuvarie_llm::Role::User, "two")
        .await
        .unwrap();
    let partial = store
        .append_assistant_message(
            sid,
            Some(u2.id),
            "r2*",
            &[],
            &[],
            true,
            TokenUsage::default(),
            0.0,
            &TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    let session = Session::from_stored(store.load_session(sid).await.unwrap());
    assert_eq!(session.leaf_id, Some(partial.id));
    assert_eq!(session.summaries.len(), 1, "the path carries the summary");
    let (mut ctx, mut event_rx) = resume_ctx(store, session).await;

    ctx.resume_last_turn(ResumeMode::Overflow).await;

    // The request is the compacted conversation: the summary replaces everything
    // before it, and the reply's trailing run rides as an assistant prefill.
    let guard = ctx.session.as_ref().unwrap().lock().await;
    let plan = ResumePlan::of(&guard).expect("a turn to resume");
    assert_eq!(plan.prompt.role, shuvarie_llm::Role::Assistant);
    assert_eq!(plan.prompt.content, "r2*");
    let prior: Vec<&str> = plan.prior.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(prior, vec!["summary of one", "two"]);
    let continuation = plan
        .continuation
        .expect("the interrupted row is continued, not duplicated");
    assert_eq!(continuation.message_id, partial.id);
    assert_eq!(
        continuation.seq, 4,
        "the partial's index in the compacted path"
    );
    assert!(
        continuation.prefilled,
        "the prefill continues the partial's trailing run"
    );
    drop(guard);

    // The pane reloads the compacted session — the history under the turn moved
    // — and then the replay hits the harness's no-active-provider guard.
    let first = event_rx.recv().await.expect("the pane reload");
    assert!(
        matches!(first, Event::Forked { .. }),
        "unexpected event: {first:?}"
    );
    let second = event_rx.recv().await.expect("replay guard error");
    assert!(
        matches!(second, Event::StreamError { ref error } if error == "no active provider"),
        "unexpected event: {second:?}"
    );
}

#[tokio::test]
async fn turn_retry_resume_does_not_rewind_past_a_user_tip() {
    // When the turn failed before producing any output (no assistant row
    // exists), the active tip is the user prompt itself: the resume leaves
    // it there and replays it as-is — the retried attempt's output appends
    // under the prompt as the branch's reply.
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("retry", None, None, None)
        .await
        .unwrap();
    let prompt = store
        .append_message(sid, None, shuvarie_llm::Role::User, "hi")
        .await
        .unwrap();
    let session = Session::from_stored(store.load_session(sid).await.unwrap());
    let (mut ctx, mut event_rx) = resume_ctx(store, session).await;

    ctx.resume_last_turn(ResumeMode::TurnRetry).await;

    let stored = ctx.store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(prompt.id),
        "the prompt stays the active tip"
    );
    let guard = ctx.session.as_ref().unwrap().lock().await;
    assert_eq!(guard.messages.len(), 1, "the prompt survives the resume");
    assert_eq!(guard.messages[0].content, "hi");
    drop(guard);
    // Nothing to continue: the resume replays the prompt with no reply row
    // attached — the request is the original one, unchanged — and the attempt
    // hits the harness's no-active-provider guard.
    let guard = ctx.session.as_ref().unwrap().lock().await;
    let request = ResumePlan::of(&guard).expect("a turn to resume");
    assert_eq!(request.prompt.role, shuvarie_llm::Role::User);
    assert_eq!(request.prompt.content, "hi");
    assert!(request.prior.is_empty(), "the prompt itself is replayed");
    assert!(request.continuation.is_none(), "no reply row to continue");
    drop(guard);
    let first = event_rx.recv().await.expect("replay guard error");
    assert!(
        matches!(first, Event::StreamError { ref error } if error == "no active provider"),
        "unexpected event: {first:?}"
    );
}

#[tokio::test]
async fn turn_retry_resume_continues_the_interrupted_reply() {
    // A failed turn deeper in the session: the retry starts at the final
    // branch node (the partial tip — the leaf never moves) and continues the
    // turn's reply — not the first prompt, and not the turn from its prompt
    // again.
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("retry", None, None, None)
        .await
        .unwrap();
    let u1 = store
        .append_message(sid, None, shuvarie_llm::Role::User, "one")
        .await
        .unwrap();
    let a1 = store
        .append_assistant_message(
            sid,
            Some(u1.id),
            "r1",
            &[],
            &[],
            false,
            TokenUsage::default(),
            0.0,
            &TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    let u2 = store
        .append_message(sid, Some(a1.id), shuvarie_llm::Role::User, "two")
        .await
        .unwrap();
    let partial = store
        .append_assistant_message(
            sid,
            Some(u2.id),
            "r2*",
            &[],
            &[],
            true,
            TokenUsage::default(),
            0.0,
            &TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    let session = Session::from_stored(store.load_session(sid).await.unwrap());
    assert_eq!(session.leaf_id, Some(partial.id));
    let (mut ctx, mut event_rx) = resume_ctx(store, session).await;

    ctx.resume_last_turn(ResumeMode::TurnRetry).await;

    let stored = ctx.store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(partial.id),
        "the partial stays the active tip (the retry continues the branch)"
    );
    let guard = ctx.session.as_ref().unwrap().lock().await;
    // The retried request continues the interrupted reply with no cue at all:
    // the reply's own text is re-sent as an assistant prefill, so the model
    // simply carries on with that sentence.
    let request = ResumePlan::of(&guard).expect("a turn to resume");
    assert_eq!(request.prompt.role, shuvarie_llm::Role::Assistant);
    assert_eq!(request.prompt.content, "r2*");
    let prior: Vec<&str> = request.prior.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(prior, vec!["one", "r1", "two"]);
    // The retry fills the partial row, it does not write a second reply.
    let continuation = request.continuation.expect("the partial row is continued");
    assert_eq!(continuation.message_id, partial.id);
    assert_eq!(continuation.seq, 3);
    assert!(
        continuation.prefilled,
        "the prefill continues the partial's trailing run mid-way"
    );
    drop(guard);
    let first = event_rx.recv().await.expect("replay guard error");
    assert!(
        matches!(first, Event::StreamError { ref error } if error == "no active provider"),
        "unexpected event: {first:?}"
    );
}

#[tokio::test]
async fn turn_retry_resume_keeps_the_turn_after_an_empty_retry_tip() {
    // The reported restart: a long single-prompt turn drops mid-way, the
    // retried attempt reasons or calls tools and drops again before writing
    // any text, so the branch tip is an empty assistant row. The next retry
    // must still carry the first attempt's partial reply — the old fallback
    // replayed the turn's prompt with an empty prior, so the model read the
    // bare task as a fresh request and started the whole task over.
    let mut store = Store::open_in_memory().await.unwrap();
    let sid = store
        .create_session("retry", None, None, None)
        .await
        .unwrap();
    let prompt = store
        .append_message(sid, None, shuvarie_llm::Role::User, "do the task")
        .await
        .unwrap();
    let partial = store
        .append_assistant_message(
            sid,
            Some(prompt.id),
            "halfway through the task",
            &[],
            &[],
            true,
            TokenUsage::default(),
            0.0,
            &TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    // The retried attempt: reasoning and a tool call, no text at all.
    let empty = store
        .append_assistant_message(
            sid,
            Some(partial.id),
            "",
            &[],
            &[],
            true,
            TokenUsage::default(),
            0.0,
            &TokenUsage::default(),
            &shuvarie_db::Attribution::default(),
            None,
        )
        .await
        .unwrap();
    let session = Session::from_stored(store.load_session(sid).await.unwrap());
    assert_eq!(session.leaf_id, Some(empty.id));
    let (mut ctx, mut event_rx) = resume_ctx(store, session).await;

    ctx.resume_last_turn(ResumeMode::TurnRetry).await;

    let stored = ctx.store.load_session(sid).await.unwrap();
    assert_eq!(
        stored.leaf_id,
        Some(empty.id),
        "the tip (with its tool records) stays the active branch node"
    );
    let guard = ctx.session.as_ref().unwrap().lock().await;
    let request = ResumePlan::of(&guard).expect("a turn to resume");
    // The empty tip carries nothing, so the path ends on the first partial's
    // text: that is what the model is handed back, mid-turn, to continue.
    assert_eq!(request.prompt.role, shuvarie_llm::Role::Assistant);
    assert_eq!(request.prompt.content, "halfway through the task");
    let prior: Vec<&str> = request.prior.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(prior, vec!["do the task"]);
    // The empty tip is still the turn's reply row: the retry fills it instead
    // of leaving a blank row and appending a second reply under it.
    let continuation = request.continuation.expect("the empty tip is continued");
    assert_eq!(continuation.message_id, empty.id);
    assert_eq!(continuation.seq, 2);
    assert!(
        continuation.prefilled,
        "the first partial's text is re-sent as the assistant prefill"
    );
    drop(guard);
    let first = event_rx.recv().await.expect("replay guard error");
    assert!(
        matches!(first, Event::StreamError { ref error } if error == "no active provider"),
        "unexpected event: {first:?}"
    );
}

#[test]
fn headless_preamble_note_is_appended() {
    let base = preamble_notes("Base".to_string(), false, false, false, false, None, 1);
    assert_eq!(base, "Base");

    let headless = preamble_notes("Base".to_string(), false, false, true, false, None, 1);
    assert!(headless.starts_with("Base\n\n"), "{headless}");
    assert!(headless.contains(HEADLESS_NOTE), "{headless}");

    // Both notes can coexist (web search available and headless).
    let both = preamble_notes("Base".to_string(), true, false, true, false, None, 1);
    assert!(both.contains("Web search is available"), "{both}");
    assert!(both.contains(HEADLESS_NOTE), "{both}");
}

/// The codemode note rides only the turns that offer the script tool, and it
/// draws the line the tool's whole point rests on: scripts for complex or
/// script-only work, a direct call for the straightforward case.
#[test]
fn codemode_preamble_note_is_appended() {
    let off = preamble_notes("Base".to_string(), false, false, false, false, None, 1);
    assert!(!off.contains(CODEMODE_NOTE), "{off}");

    let on = preamble_notes(
        "Base".to_string(),
        false,
        false,
        false,
        false,
        Some(Mode::DeclareBuiltin),
        1,
    );
    assert!(on.starts_with("Base\n\n"), "{on}");
    assert!(on.contains(CODEMODE_NOTE), "{on}");
    assert!(on.contains("complex, multi-step work"), "{on}");
    assert!(on.contains("for every tool marked `script only`"), "{on}");
    assert!(
        on.contains(
            "For a straightforward call to a tool in your roster, call it directly instead."
        ),
        "{on}"
    );

    // `only` mode leaves a script as the only route, so the direct-call escape
    // hatch is replaced rather than repeated.
    let only = preamble_notes(
        "Base".to_string(),
        false,
        false,
        false,
        false,
        Some(Mode::Only),
        1,
    );
    assert!(only.contains(CODEMODE_ONLY_NOTE), "{only}");
    assert!(
        only.contains("reachable only from inside a script"),
        "{only}"
    );
    assert!(!only.contains(CODEMODE_NOTE), "{only}");
}

/// A turn whose batch may run calls in parallel tells the model so: the calls
/// it batches in one message need not run one after another, so only
/// independent ones belong together. A sequential scene (`tool-concurrency 1`)
/// leaves that note off.
#[test]
fn concurrency_preamble_note_is_appended() {
    let sequential = preamble_notes("Base".to_string(), false, false, false, false, None, 1);
    assert_eq!(sequential, "Base", "no note when the batch is sequential");

    let parallel = preamble_notes("Base".to_string(), false, false, false, false, None, 5);
    assert!(parallel.starts_with("Base\n\n"), "{parallel}");
    assert!(parallel.contains(CONCURRENCY_NOTE), "{parallel}");
    assert!(
        parallel.contains("not guaranteed to run sequentially"),
        "{parallel}"
    );
}

/// The subagent note rides only the turns that offer delegation, and names the
/// one generic `subagent` tool. The base preamble must not advertise tools the
/// roster no longer has.
#[test]
fn subagent_preamble_note_is_appended() {
    let off = preamble_notes("Base".to_string(), false, false, false, false, None, 1);
    assert_eq!(off, "Base", "no note when the scene disables subagents");

    let on = preamble_notes("Base".to_string(), false, true, false, false, None, 1);
    assert!(on.starts_with("Base\n\n"), "{on}");
    assert!(on.contains(SUBAGENT_NOTE), "{on}");
    assert!(on.contains("`subagent` tool"), "{on}");

    for retired in ["explore_workspace", "run_tests", "edit_files"] {
        assert!(
            !AGENT_PREAMBLE.contains(retired),
            "retired tool {retired} still named in the preamble"
        );
    }
}

/// The goal-mode note rides only turns with an active `/goal`, and names the
/// `goal` tool the agent closes the goal through.
#[test]
fn goal_preamble_note_is_appended() {
    let off = preamble_notes("Base".to_string(), false, false, false, false, None, 1);
    assert_eq!(off, "Base", "no note without an active goal");

    let on = preamble_notes("Base".to_string(), false, false, false, true, None, 1);
    assert!(on.starts_with("Base\n\n"), "{on}");
    assert!(on.contains(GOAL_NOTE), "{on}");
    assert!(on.contains("stop hook blocks the stop"), "{on}");
    assert!(on.contains("`goal` tool"), "{on}");
}

/// The stop hook keeps a turn alive across continuations and stops the moment
/// the goal is closed: each continuation bumps the count and carries the
/// reminder; a completed (or replaced) goal reports no continuation.
#[tokio::test]
async fn goal_stop_hook_continues_until_the_goal_closes() {
    let store = Store::open_in_memory().await.unwrap();
    let (mut ctx, mut event_rx) = resume_ctx(store, Session::new()).await;

    assert!(
        ctx.goal_stop_hook().await.is_none(),
        "nothing to continue without a goal"
    );

    let prompt = ctx.start_goal("  Make every test pass  ").await;
    assert_eq!(prompt, "/goal Make every test pass");
    match event_rx.recv().await {
        Some(Event::GoalChanged { goals }) => {
            assert_eq!(goals.len(), 1);
            assert_eq!(goals[0].status, crate::goal::GoalStatus::Active);
            assert_eq!(goals[0].objective, "Make every test pass");
        }
        other => panic!("expected GoalChanged, got {other:?}"),
    }
    assert!(
        ctx.goal_tool_context().is_some(),
        "the `goal` tool is offered while a goal is active"
    );

    let first = ctx.goal_stop_hook().await.expect("the goal continues");
    assert!(first.contains("goal check #1"), "{first}");
    assert!(first.contains("Make every test pass"), "{first}");
    match event_rx.recv().await {
        Some(Event::GoalChanged { goals }) => assert_eq!(goals[0].continuations, 1),
        other => panic!("expected GoalChanged, got {other:?}"),
    }
    let second = ctx
        .goal_stop_hook()
        .await
        .expect("the goal continues again");
    assert!(second.contains("goal check #2"), "{second}");

    let goal_id = ctx.goal.active().expect("still active").id;
    ctx.goal
        .complete(goal_id, Some("cargo test passes".into()))
        .unwrap();
    assert!(
        ctx.goal_stop_hook().await.is_none(),
        "a completed goal ends the goal work"
    );
    assert!(
        ctx.goal_tool_context().is_none(),
        "the `goal` tool leaves the roster once the goal is closed"
    );
}

/// Starting a second `/goal` cancels the first and broadcasts both states;
/// clearing the board (a session reset) broadcasts the empty list.
#[tokio::test]
async fn starting_a_goal_replaces_the_active_one_and_clear_empties_the_board() {
    let store = Store::open_in_memory().await.unwrap();
    let (mut ctx, mut event_rx) = resume_ctx(store, Session::new()).await;

    ctx.start_goal("First").await;
    let _ = event_rx.recv().await;
    ctx.start_goal("Second").await;
    match event_rx.recv().await {
        Some(Event::GoalChanged { goals }) => {
            assert_eq!(goals.len(), 2);
            assert_eq!(goals[0].status, crate::goal::GoalStatus::Cancelled);
            assert_eq!(goals[1].status, crate::goal::GoalStatus::Active);
            assert_eq!(goals[1].objective, "Second");
        }
        other => panic!("expected GoalChanged, got {other:?}"),
    }
    assert_eq!(
        ctx.goal_tool_context().map(|ctx| ctx.goal_id),
        Some(2),
        "the tool is bound to the replacement goal"
    );

    ctx.clear_goal().await;
    match event_rx.recv().await {
        Some(Event::GoalChanged { goals }) => assert!(goals.is_empty()),
        other => panic!("expected GoalChanged, got {other:?}"),
    }
    assert!(ctx.goal_tool_context().is_none());
}

/// A config save writes the target file's own layer, never the chain merge the
/// core runs on: a file's `permissions` section keeps exactly its own rules
/// across saves (no built-in baseline materialized, no rules duplicated) and
/// only the edited field changes.
#[test]
fn saving_a_config_edit_keeps_the_files_own_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.kdl");
    std::fs::write(
        &path,
        "permissions {\n    paths {\n        deny \"secrets/\"\n    }\n}\ncodemode {\n    timeout-ms 9000\n}\n",
    )
    .unwrap();

    // Saving a theme edit leaves the file's permissions and the codemode
    // budgets it does not own alone.
    let theme = Some("Kanagawa:wave".to_string());
    for _ in 0..3 {
        save_config_layer(&path, ConfigEdit::UiTheme(&theme)).unwrap();
    }
    let loaded = Config::load_from(&path).unwrap();
    let rules: Vec<&str> = loaded
        .permissions
        .paths
        .rules
        .iter()
        .map(|rule| rule.path.as_str())
        .collect();
    assert_eq!(rules, ["secrets/"], "saved exactly the file's own rule");
    assert_eq!(
        loaded.permissions.default, None,
        "builtin verb not baked in"
    );
    assert_eq!(loaded.ui.theme.as_deref(), Some("Kanagawa:wave"));
    assert_eq!(loaded.codemode.timeout_ms, 9000, "budgets preserved");

    // A codemode edit writes just its three switches, preserving the budgets.
    save_config_layer(
        &path,
        ConfigEdit::Codemode {
            enabled: shuvarie_config::CodemodeEnabled::Auto,
            mode: shuvarie_config::CodemodeMode::Only,
            store: true,
        },
    )
    .unwrap();
    let loaded = Config::load_from(&path).unwrap();
    assert_eq!(
        loaded.codemode.enabled,
        shuvarie_config::CodemodeEnabled::Auto
    );
    assert_eq!(loaded.codemode.mode, shuvarie_config::CodemodeMode::Only);
    assert!(loaded.codemode.store);
    assert_eq!(loaded.codemode.timeout_ms, 9000, "budgets preserved");
    assert_eq!(loaded.ui.theme.as_deref(), Some("Kanagawa:wave"));
    let rules: Vec<&str> = loaded
        .permissions
        .paths
        .rules
        .iter()
        .map(|rule| rule.path.as_str())
        .collect();
    assert_eq!(rules, ["secrets/"], "still the file's own rules only");
}

/// A config file without a `permissions` section gains none on a save: the
/// built-in baseline stays implicit.
#[test]
fn saving_a_config_edit_never_writes_the_builtin_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.kdl");
    std::fs::write(&path, "").unwrap();

    let theme = Some("Kanagawa".to_string());
    save_config_layer(&path, ConfigEdit::UiTheme(&theme)).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("theme"), "{text}");
    assert!(!text.contains("permissions"), "{text}");
}

fn side_stream(items: Vec<StreamItem>) -> shuvarie_llm::StreamStream {
    Box::pin(futures_util::stream::iter(items))
}

async fn collect_side_events(items: Vec<StreamItem>) -> Vec<crate::event::SideQuestionEvent> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Event>(64);
    stream_side_question_to_events(
        7,
        side_stream(items),
        tx,
        2,
        crate::permissions::DenyCut::default(),
    )
    .await;
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::SideQuestion { id, event } => {
                assert_eq!(id, 7, "the fork's id rides every side event");
                out.push(event);
            }
            other => panic!("side stream must emit only SideQuestion events, got {other:?}"),
        }
    }
    out
}

/// A side-question stream mirrors the main turn's tool, subagent, reasoning
/// and text events, but every event rides `Event::SideQuestion`: the side run
/// has no path to the main chat, its busy status, usage, or the store.
#[tokio::test]
async fn side_question_stream_maps_tools_and_subagents() {
    use crate::event::SideQuestionEvent;

    let events = collect_side_events(vec![
        StreamItem::Delta {
            text: "looking".into(),
            parent: None,
        },
        StreamItem::Reasoning {
            text: "hmm".into(),
            parent: None,
        },
        StreamItem::ToolStart {
            name: "read_file".into(),
            args: serde_json::json!({ "path": "a.rs" }),
            parent: None,
            call_id: "c1".into(),
        },
        StreamItem::ToolResult {
            name: "read_file".into(),
            output: "ok".into(),
            ok: true,
            parent: None,
            file_change: None,
            streams: None,
            call_id: "c1".into(),
        },
        StreamItem::SubagentStart {
            title: "Check".into(),
            instruction: "check".into(),
            call_id: "s1".into(),
        },
        StreamItem::Delta {
            text: "working".into(),
            parent: Some("s1".into()),
        },
        StreamItem::Reasoning {
            text: "why".into(),
            parent: Some("s1".into()),
        },
        StreamItem::ToolStart {
            name: "grep".into(),
            args: serde_json::json!({}),
            parent: Some("s1".into()),
            call_id: "inner".into(),
        },
        StreamItem::ToolResult {
            name: "grep".into(),
            output: "hit".into(),
            ok: true,
            parent: Some("s1".into()),
            file_change: None,
            streams: None,
            call_id: "inner".into(),
        },
        StreamItem::ToolResult {
            name: "subagent".into(),
            output: "report".into(),
            ok: true,
            parent: None,
            file_change: None,
            streams: None,
            call_id: "s1".into(),
        },
        StreamItem::Done {
            text: "done".into(),
            usage: TokenUsage::default(),
        },
    ])
    .await;

    let mut iter = events.iter();
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::Token { content }) if content == "looking"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::Reasoning { content }) if content == "hmm"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::ToolStarted { name, parent: None, call_id, waiting: false, .. })
            if name == "read_file" && call_id == "c1"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::ToolFinished { name, ok: true, parent: None, call_id, .. })
            if name == "read_file" && call_id == "c1"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::SubagentStarted { title, instruction, call_id, waiting: false })
            if title == "Check" && instruction == "check" && call_id == "s1"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::SubagentText { parent, text })
            if parent == "s1" && text == "working"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::SubagentReasoning { parent, text })
            if parent == "s1" && text == "why"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::ToolStarted { name, parent: Some(parent), call_id, waiting: false, .. })
            if name == "grep" && parent == "s1" && call_id == "inner"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::ToolFinished { name, ok: true, parent: Some(parent), call_id, .. })
            if name == "grep" && parent == "s1" && call_id == "inner"
    ));
    assert!(matches!(
        iter.next(),
        Some(SideQuestionEvent::SubagentFinished { ok: true, output, call_id, .. })
            if output == "report" && call_id == "s1"
    ));
    assert!(matches!(iter.next(), Some(SideQuestionEvent::Done)));
    assert!(iter.next().is_none(), "no trailing events: {events:?}");
}

/// A provider that reports its answer only in the final item still fills the
/// panel, since the fork has no persisted row to fall back on.
#[tokio::test]
async fn side_question_final_only_reply_becomes_a_token_before_done() {
    use crate::event::SideQuestionEvent;

    let events = collect_side_events(vec![StreamItem::Done {
        text: "the answer".into(),
        usage: TokenUsage::default(),
    }])
    .await;
    assert!(matches!(
        events.as_slice(),
        [
            SideQuestionEvent::Token { content },
            SideQuestionEvent::Done,
        ] if content == "the answer"
    ));
}

#[tokio::test]
async fn side_question_stream_reports_terminal_failures() {
    use crate::event::SideQuestionEvent;

    let cancelled = collect_side_events(vec![StreamItem::Cancelled {
        reason: "cancelled by the user".into(),
    }])
    .await;
    assert!(matches!(
        cancelled.as_slice(),
        [SideQuestionEvent::Cancelled]
    ));

    let failed = collect_side_events(vec![StreamItem::Error {
        message: "boom".into(),
        reason: "Turn error".into(),
    }])
    .await;
    assert!(matches!(
        failed.as_slice(),
        [SideQuestionEvent::Error { error }] if error == "boom"
    ));

    let overflow = collect_side_events(vec![StreamItem::Overflow]).await;
    assert!(matches!(
        overflow.as_slice(),
        [SideQuestionEvent::Error { error }] if error.contains("context budget")
    ));
}

/// With no active provider the side question still opens its panel (Started)
/// and then reports why it could not run, without touching the main session.
#[tokio::test]
async fn side_question_without_active_provider_starts_then_reports_error() {
    use crate::event::SideQuestionEvent;

    let store = Store::open_in_memory().await.unwrap();
    let (mut ctx, mut rx) = resume_ctx(store, Session::new()).await;
    ctx.start_side_question(9, "why is the sky blue?".into())
        .await;

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(matches!(
        events.first(),
        Some(Event::SideQuestion { id: 9, event: SideQuestionEvent::Started { question } })
            if question == "why is the sky blue?"
    ));
    assert!(matches!(
        events.last(),
        Some(Event::SideQuestion { id: 9, event: SideQuestionEvent::Error { error } })
            if error.contains("no active provider")
    ));
    assert!(
        ctx.session
            .as_ref()
            .expect("session")
            .lock()
            .await
            .messages
            .is_empty(),
        "the fork never writes to the main session"
    );
    assert!(
        ctx.store.list_sessions().await.unwrap().is_empty(),
        "the side question never creates a session row"
    );
}

/// Several `/btw` forks may run at once: each starts and fails under its own
/// id, and one starting does not replace the other.
#[tokio::test]
async fn two_side_questions_keep_their_own_ids() {
    use crate::event::SideQuestionEvent;

    let store = Store::open_in_memory().await.unwrap();
    let (mut ctx, mut rx) = resume_ctx(store, Session::new()).await;
    ctx.start_side_question(1, "first?".into()).await;
    ctx.start_side_question(2, "second?".into()).await;

    let mut started = HashMap::new();
    let mut errors = HashMap::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::SideQuestion {
                id,
                event: SideQuestionEvent::Started { question },
            } => {
                started.insert(id, question);
            }
            Event::SideQuestion {
                id,
                event: SideQuestionEvent::Error { error },
            } => {
                errors.insert(id, error);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert_eq!(started.get(&1).map(String::as_str), Some("first?"));
    assert_eq!(started.get(&2).map(String::as_str), Some("second?"));
    assert!(
        errors
            .get(&1)
            .is_some_and(|error| error.contains("no active provider"))
    );
    assert!(
        errors
            .get(&2)
            .is_some_and(|error| error.contains("no active provider"))
    );
    assert!(
        ctx.side_runs.is_empty(),
        "failed starts leave no run behind"
    );
}

/// Stopping one fork removes only that fork's run and dismisses only the
/// permission/passphrase asks it left pending; other forks and the main turn's
/// asks stay untouched.
#[tokio::test]
async fn stopping_a_side_question_dismisses_only_its_asks() {
    let store = Store::open_in_memory().await.unwrap();
    let (mut ctx, _rx) = resume_ctx(store, Session::new()).await;
    for id in [1_u64, 2] {
        let flow = shuvarie_llm::FlowControl::new();
        let task = tokio::spawn(std::future::pending::<()>());
        ctx.side_runs.insert(id, SideRun { flow, task });
    }
    let (perm_tx, _perm_rx) = tokio::sync::oneshot::channel();
    let (pass_tx, _pass_rx) = tokio::sync::oneshot::channel();
    let mut pending_permissions: HashMap<u64, PendingPermission> = HashMap::from([
        (10, (Some(1), perm_tx)),
        (11, (Some(2), oneshot::channel().0)),
        (12, (None, oneshot::channel().0)),
    ]);
    let mut pending_passphrases: HashMap<u64, PendingPassphrase> = HashMap::from([
        (20, (Some(1), pass_tx)),
        (21, (Some(2), tokio::sync::oneshot::channel().0)),
        (22, (None, tokio::sync::oneshot::channel().0)),
    ]);

    stop_side_question(
        &mut ctx,
        1,
        &mut pending_permissions,
        &mut pending_passphrases,
    )
    .await;

    assert!(!ctx.side_runs.contains_key(&1));
    assert!(
        ctx.side_runs.contains_key(&2),
        "the other fork keeps running"
    );
    assert!(!pending_permissions.contains_key(&10));
    assert!(pending_permissions.contains_key(&11));
    assert!(pending_permissions.contains_key(&12));
    assert!(!pending_passphrases.contains_key(&20));
    assert!(pending_passphrases.contains_key(&21));
    assert!(pending_passphrases.contains_key(&22));
}

/// `/settings` edits write the target layer's own file: the global tab edits
/// the explicit/global file, the local tab the workspace candidate, and a
/// default value removes the corresponding field (and its emptied section).
#[test]
fn settings_edits_target_one_layer_and_remove_defaults() {
    use shuvarie_config::{CodemodeConfig, RetryConfig, SettingId, SettingValue};

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let global = workspace.join("global.kdl");
    let grants = TrustGrants::all();

    let edits = vec![
        SettingEdit {
            id: SettingId::UiFrameRate,
            value: Some(SettingValue::Number(30)),
        },
        SettingEdit {
            id: SettingId::CodemodeTimeoutMs,
            value: Some(SettingValue::Number(5000)),
        },
    ];
    apply_settings_edits(
        Some(&global),
        workspace,
        &grants,
        SettingsScope::Global,
        &edits,
    )
    .unwrap();
    let loaded = Config::load_from(&global).unwrap();
    assert_eq!(loaded.ui.frame_rate, 30);
    assert_eq!(loaded.codemode.timeout_ms, 5000);

    // A local edit lands in the workspace's own layer and leaves the global
    // file alone.
    apply_settings_edits(
        None,
        workspace,
        &grants,
        SettingsScope::Local,
        &[SettingEdit {
            id: SettingId::RetryMaxRetries,
            value: Some(SettingValue::Number(4)),
        }],
    )
    .unwrap();
    let local_path = Config::local_config_path(workspace);
    let local = Config::load_from(&local_path).unwrap();
    assert_eq!(local.retry.max_retries, 4);
    assert_eq!(
        Config::load_from(&global).unwrap().retry.max_retries,
        RetryConfig::default().max_retries,
        "the local edit left the global file untouched"
    );

    // Resetting to the default removes the field, and an emptied section goes
    // with it.
    apply_settings_edits(
        Some(&global),
        workspace,
        &grants,
        SettingsScope::Global,
        &[SettingEdit {
            id: SettingId::CodemodeTimeoutMs,
            value: None,
        }],
    )
    .unwrap();
    let text = std::fs::read_to_string(&global).unwrap();
    assert!(!text.contains("codemode"), "{text:?}");
    assert_eq!(
        Config::load_from(&global).unwrap().codemode.timeout_ms,
        CodemodeConfig::default().timeout_ms
    );
}

#[test]
fn local_settings_refuse_explicit_and_untrusted_targets() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let global = workspace.join("explicit.kdl");

    let err = apply_settings_edits(
        Some(&global),
        workspace,
        &TrustGrants::all(),
        SettingsScope::Local,
        &[],
    )
    .unwrap_err();
    assert!(err.to_string().contains("explicit"), "{err}");

    let denied = TrustGrants::from_categories([Category::Skills]);
    let err =
        apply_settings_edits(None, workspace, &denied, SettingsScope::Local, &[]).unwrap_err();
    assert!(err.to_string().contains("not trusted"), "{err}");
    assert!(
        !Config::local_config_path(workspace).exists(),
        "a refused local save writes no file"
    );
}

#[test]
fn settings_snapshot_reports_paths_and_read_only_layers() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let global = workspace.join("explicit.kdl");
    std::fs::write(&global, "ui { frame-rate 30 }").unwrap();
    let effective = Config::load_explicit(&global).unwrap();

    let snapshot =
        build_settings_snapshot(&effective, workspace, &TrustGrants::all(), Some(&global)).unwrap();
    assert_eq!(snapshot.global_path, global);
    assert_eq!(snapshot.global.ui.frame_rate, 30);
    assert_eq!(snapshot.effective.ui.frame_rate, 30);
    assert!(snapshot.explicit_config);
    assert!(!snapshot.local_writable);
    assert!(
        snapshot
            .local_readonly_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("explicit")),
        "{:?}",
        snapshot.local_readonly_reason
    );
}
