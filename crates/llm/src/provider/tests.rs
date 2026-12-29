use super::*;
use crate::tool::Tool;
use futures_util::StreamExt;
use serde_json::json;

/// A provider kind without a vendor dialect (the tests' common shape).
fn kind(t: selune::ProviderType) -> ProviderKind {
    ProviderKind::new(t, None)
}

/// A provider kind riding one of Selune's openai-compat vendor dialects.
fn vendor(d: selune::Dialect) -> ProviderKind {
    ProviderKind::new(selune::ProviderType::OpenaiCompat, Some(d))
}

fn pending_stream() -> impl futures_core::Stream<Item = StreamItem> + Send + 'static {
    futures_util::stream::pending::<StreamItem>()
}

#[test]
fn turn_text_single_request_stays_byte_identical() {
    let mut turn = TurnText::default();
    assert_eq!(turn.push("Hello ".into()), "Hello ");
    assert_eq!(turn.push("world".into()), "world");
    assert_eq!(turn.take(), "Hello world");
}

#[test]
fn turn_text_joins_runs_after_tool_with_paragraph_break() {
    let mut turn = TurnText::default();
    assert_eq!(turn.push("Run one.".into()), "Run one.");
    turn.tool_called();
    assert_eq!(turn.push("Run two.".into()), "\n\nRun two.");
    assert_eq!(turn.take(), "Run one.\n\nRun two.");
}

#[test]
fn turn_text_tool_only_prefix_gets_no_leading_break() {
    let mut turn = TurnText::default();
    turn.tool_called();
    assert_eq!(turn.push("First text.".into()), "First text.");
    turn.tool_called();
    turn.tool_called();
    assert_eq!(turn.push("Second text.".into()), "\n\nSecond text.");
    assert_eq!(turn.take(), "First text.\n\nSecond text.");
}

#[test]
fn turn_text_rearms_between_every_run() {
    let mut turn = TurnText::default();
    turn.push("a".into());
    turn.tool_called();
    turn.push("b".into());
    turn.tool_called();
    turn.push("c".into());
    assert_eq!(turn.take(), "a\n\nb\n\nc");
}

#[test]
fn result_cap_follows_the_budget_per_result_limit() {
    // `[context] tool_output_max_chars` reaches rig as a token count at
    // the chars/4 heuristic; the fresh-result cap reads the same limit
    // back in characters.
    let budget = riglite::context::Budget::new(200_000).per_result(4_000);
    assert_eq!(result_cap(&budget), 16_000);
    let uncapped = riglite::context::Budget::new(200_000).per_result(u64::MAX);
    assert_eq!(result_cap(&uncapped), 0, "rig's no-limit spelling");
}

/// The run reports argument fragments and part boundaries the bridge has no
/// consumer for: they are dropped from the stream the core polls, not
/// forwarded as empty deltas.
#[tokio::test]
async fn unmapped_run_events_are_dropped() {
    let stream: riglite::agent::StreamingResult = Box::pin(futures_util::stream::iter([
        Ok(riglite::agent::RunEvent::ToolCallDelta {
            part: riglite::streaming::Part::new(0),
            json: "{\"path\"".into(),
        }),
        Ok(riglite::agent::RunEvent::PartStarted {
            part: riglite::streaming::Part::new(0),
            kind: riglite::streaming::PartKind::ToolCall,
            name: None,
        }),
    ]));
    let mut mapped = map_agent_stream(stream, Vec::new(), false, FileChangeHook::new());
    assert!(mapped.next().await.is_none());
}

#[tokio::test]
async fn merge_streams_yields_main_and_worker_items() {
    let (worker_tx, worker_rx) = tokio::sync::mpsc::channel(8);
    let main_stream = futures_util::stream::iter(vec![StreamItem::Delta {
        text: "main".into(),
        parent: None,
    }]);
    let mut merged = merge_streams(main_stream, vec![worker_rx]);
    let worker_items = [
        StreamItem::ToolStart {
            name: "read_file".into(),
            args: json!({ "path": "x.rs" }),
            parent: Some("spawn-1".into()),
            call_id: "w1".into(),
        },
        StreamItem::ToolResult {
            name: "read_file".into(),
            output: "ok".into(),
            ok: true,
            parent: Some("spawn-1".into()),
            file_change: None,
            streams: None,
            call_id: "w1".into(),
        },
    ];
    let _ = worker_tx.send(worker_items[0].clone()).await;
    let _ = worker_tx.send(worker_items[1].clone()).await;
    drop(worker_tx);
    let mut collected = Vec::new();
    while let Some(item) = merged.next().await {
        collected.push(item);
    }
    assert_eq!(collected.len(), 3, "main delta + two worker items");
    assert!(collected.contains(&worker_items[0]));
    assert!(collected.contains(&worker_items[1]));
    assert!(collected.contains(&StreamItem::Delta {
        text: "main".into(),
        parent: None,
    }));
}

#[tokio::test]
async fn merge_streams_drains_workers_after_main_done() {
    // `select_all` is round-robin but polls the main stream first, so a
    // worker item queued at the moment `Done` arrives is yielded after
    // it. The merged stream must keep yielding until the receiver
    // drains — the core only sends `Event::StreamDone` once it returns
    // `None`.
    let (worker_tx, worker_rx) = tokio::sync::mpsc::channel(8);
    let done = StreamItem::Done {
        text: "final".into(),
        usage: crate::TokenUsage::default(),
    };
    let worker_item = StreamItem::ToolResult {
        name: "grep".into(),
        output: "found".into(),
        ok: true,
        parent: Some("spawn-1".into()),
        file_change: None,
        streams: None,
        call_id: "w2".into(),
    };
    let _ = worker_tx.send(worker_item.clone()).await;
    drop(worker_tx);
    let mut merged = merge_streams(
        futures_util::stream::iter(vec![done.clone()]),
        vec![worker_rx],
    );
    let mut collected = Vec::new();
    while let Some(item) = merged.next().await {
        collected.push(item);
    }
    assert_eq!(
        collected,
        vec![done, worker_item],
        "worker items must trail Done, never be dropped"
    );
}

#[tokio::test]
async fn merge_streams_emits_worker_items_even_when_main_pending() {
    let (worker_tx, worker_rx) = tokio::sync::mpsc::channel(8);
    let mut merged = merge_streams(pending_stream(), vec![worker_rx]);
    let item = StreamItem::SubagentStart {
        title: "run the tests".into(),
        instruction: "run the tests".into(),
        call_id: "w3".into(),
    };
    let _ = worker_tx.send(item.clone()).await;
    let got = tokio::time::timeout(std::time::Duration::from_secs(2), merged.next())
        .await
        .expect("worker item should arrive")
        .expect("stream should not end");
    assert_eq!(got, item);
}

#[tokio::test]
async fn subagent_missing_instruction_returns_error() {
    let client = ProviderClient::build(kind(selune::ProviderType::Ollama), None, None).unwrap();
    let usage = std::sync::Arc::new(std::sync::Mutex::new(crate::TokenUsage::default()));
    let subagent = crate::agent::SubagentTool::new(
        "a test subagent",
        "you are a test subagent",
        client,
        "test-model",
        std::sync::Arc::new(|_request: crate::agent::SpawnRequest| {
            Box::pin(async {
                Ok(crate::agent::PreparedSpawn {
                    tools: Vec::new(),
                    preamble_suffix: None,
                    finish: None,
                })
            })
        }),
        usage,
        10,
        None,
    );
    let err = subagent
        .call(&mut crate::tool::ToolContext::new(), json!({}))
        .await
        .expect_err("missing instruction should fail");
    assert!(
        err.to_string().contains("instruction"),
        "error should mention instruction: {err}"
    );
}

#[test]
fn supports_embeddings_by_provider() {
    use selune::ProviderType::*;
    for p in [
        Openai,
        OpenaiCompat,
        Openrouter,
        Google,
        Ollama,
        Vercel,
        Copilot,
    ] {
        let client = ProviderClient::build(kind(p), Some("k"), None).unwrap();
        assert!(
            client.supports_embeddings(),
            "{p:?} should support embeddings"
        );
    }
    let no = [Anthropic, Bedrock, GoogleVertex, Chatgpt];
    for p in no {
        let client = ProviderClient::build(kind(p), Some("k"), None).unwrap();
        assert!(!client.supports_embeddings(), "{p:?} should not");
    }
    // The remaining embeddings-capable transports; Azure's resource
    // endpoint is required at build time.
    let azure = ProviderClient::build(kind(Azure), Some("k"), Some("https://res.openai.azure.com"))
        .unwrap();
    assert!(azure.supports_embeddings());
    for p in [Cohere, Llamafile, Voyageai] {
        let client = ProviderClient::build(kind(p), Some("k"), None).unwrap();
        assert!(
            client.supports_embeddings(),
            "{p:?} should support embeddings"
        );
    }
    // Openai-compat vendor dialects: every dialect builds, and the vendor
    // flavor decides whether embeddings exist — these wire `/embeddings`,
    // the rest do not.
    use selune::Dialect::*;
    for d in [
        Deepseek,
        Doubleword,
        Groq,
        Huggingface,
        Hyperbolic,
        Minimax,
        Mira,
        Mistral,
        Moonshot,
        Perplexity,
        Together,
        Venice,
        Xai,
        Xiaomimimo,
        Zai,
    ] {
        let supported = matches!(d, Doubleword | Mistral | Together | Venice);
        let client = ProviderClient::build(vendor(d), Some("k"), None).unwrap();
        assert_eq!(
            client.supports_embeddings(),
            supported,
            "{d:?} embedding support"
        );
    }
}

#[test]
fn generic_openai_compat_serves_chat_completions_not_responses() {
    let client = ProviderClient::build(
        kind(selune::ProviderType::OpenaiCompat),
        Some("k"),
        Some("http://localhost:8080/v1"),
    )
    .unwrap();
    let ListImpl::OpenAi(openai) = &client.list else {
        panic!("openai-compat builds an OpenAI client");
    };
    assert_eq!(
        openai.config().completion_route(),
        openai::Route::Chat,
        "a dialect-less OpenAI-compatible server only serves Chat Completions"
    );

    // A vendor dialect keeps its own Chat route.
    let deepseek =
        ProviderClient::build(vendor(selune::Dialect::Deepseek), Some("k"), None).unwrap();
    let ListImpl::OpenAi(openai) = &deepseek.list else {
        panic!("a dialect builds an OpenAI client");
    };
    assert_eq!(openai.config().completion_route(), openai::Route::Chat);

    // Official OpenAI keeps the Responses route.
    let native =
        ProviderClient::build(kind(selune::ProviderType::Openai), Some("k"), None).unwrap();
    let ListImpl::OpenAi(openai) = &native.list else {
        panic!("openai builds an OpenAI client");
    };
    assert_eq!(openai.config().completion_route(), openai::Route::Responses);
}

#[test]
fn auth_backed_clients_build_with_and_without_a_key() {
    use selune::ProviderType::*;
    for t in [Chatgpt, Copilot] {
        let keyed = ProviderClient::build(kind(t), Some("tok"), None).unwrap();
        assert_eq!(keyed.kind(), kind(t));
        let oauth = ProviderClient::build(kind(t), None, None).unwrap();
        assert_eq!(oauth.kind(), kind(t));
        let handler: crate::auth::DeviceCodeHandler = std::sync::Arc::new(|_| {});
        let prompted =
            ProviderClient::build_with_device_code(kind(t), None, None, Some(handler)).unwrap();
        assert_eq!(prompted.kind(), kind(t));
    }
}

#[test]
fn github_token_prefixes_route_to_the_exchange_flow() {
    for token in ["gho_x", "ghp_x", "ghu_x", "ghs_x", "ghr_x", "github_pat_x"] {
        assert!(is_github_token(token), "{token}");
    }
    for key in ["sk-x", "copilot-key", ""] {
        assert!(!is_github_token(key), "{key}");
    }
}

#[tokio::test]
async fn authorize_with_a_static_key_resolves_without_network() {
    use selune::ProviderType::*;
    // A pasted session/access token answers directly — no HTTP, no cache
    // files touched, no sign-in gate.
    let chatgpt = ProviderClient::build(kind(Chatgpt), Some("tok"), None).unwrap();
    chatgpt.authorize().await.expect("static token authorizes");
    let copilot = ProviderClient::build(kind(Copilot), Some("copilot-key"), None).unwrap();
    copilot
        .authorize()
        .await
        .expect("static api key authorizes");
}

#[tokio::test]
async fn authorize_rejects_non_oauth_kinds() {
    let client =
        ProviderClient::build(kind(selune::ProviderType::Openai), Some("k"), None).unwrap();
    let err = client.authorize().await.expect_err("no OAuth for openai");
    assert!(
        err.to_string().contains("OAuth sign-in"),
        "error should explain the limitation: {err}"
    );
}

#[test]
fn chatgpt_builtin_models_carry_the_codex_recommended_set() {
    let models = chatgpt_builtin_models();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert!(ids.contains(&"gpt-6-astra"), "{ids:?}");
    assert!(ids.contains(&"gpt-5.6-sol"), "{ids:?}");
    assert!(models.iter().all(|m| m.name.is_some()), "{ids:?}");
}

#[tokio::test]
async fn chatgpt_list_models_returns_builtin_constants() {
    let client = ProviderClient::build(kind(selune::ProviderType::Chatgpt), None, None).unwrap();
    let models = client.list_models().await.unwrap();
    assert!(!models.is_empty());
}

#[tokio::test]
async fn embed_unsupported_provider_errors() {
    let client =
        ProviderClient::build(kind(selune::ProviderType::Anthropic), Some("k"), None).unwrap();
    let err = client
        .embed("some-model", 768, &["hello".to_string()])
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Embedding(_)));
}

#[tokio::test]
async fn embed_empty_input_returns_empty() {
    let client = ProviderClient::build(kind(selune::ProviderType::Ollama), None, None).unwrap();
    let out = client.embed("m", 384, &[]).await.unwrap();
    assert!(out.is_empty());
}

mod early_tool_results {
    use super::*;
    use crate::tool::{ToolContext, ToolExecutionError, ToolOutput, into_dynamic};
    use riglite::agent::AgentBuilder;
    use riglite::test_utils::{MockCompletionModel, MockStreamEvent};

    struct InstantTool;

    impl Tool for InstantTool {
        const NAME: &'static str = "instant";
        type Args = serde_json::Value;
        type Output = ToolOutput;
        type Error = ToolExecutionError;

        fn description(&self) -> String {
            "finishes immediately".to_string()
        }

        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}})
        }

        async fn call(
            &self,
            _ctx: &mut ToolContext,
            _args: Self::Args,
        ) -> std::result::Result<Self::Output, Self::Error> {
            Ok::<ToolOutput, ToolExecutionError>(ToolOutput::text("instant done"))
        }
    }

    /// A tool that blocks until released, so a batch mate's result has a
    /// window to surface first.
    #[derive(Clone)]
    struct ControlledTool {
        release: std::sync::Arc<tokio::sync::Notify>,
    }

    impl ControlledTool {
        fn new(release: std::sync::Arc<tokio::sync::Notify>) -> Self {
            Self { release }
        }
    }

    impl Tool for ControlledTool {
        const NAME: &'static str = "controlled";
        type Args = serde_json::Value;
        type Output = ToolOutput;
        type Error = ToolExecutionError;

        fn description(&self) -> String {
            "waits for release".to_string()
        }

        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}})
        }

        async fn call(
            &self,
            _ctx: &mut ToolContext,
            _args: Self::Args,
        ) -> std::result::Result<Self::Output, Self::Error> {
            self.release.notified().await;
            Ok::<ToolOutput, ToolExecutionError>(ToolOutput::text("controlled done"))
        }
    }

    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    fn batch_model(slow_tool: &str) -> MockCompletionModel {
        MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("call-instant", "instant", json!({})),
                MockStreamEvent::tool_call("call-controlled", slow_tool, json!({})),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ])
    }

    async fn agent_stream(
        model: MockCompletionModel,
        tools: Vec<DynamicTool>,
        has_subagent: bool,
    ) -> StreamStream {
        let (early_tx, early_rx) = tokio::sync::mpsc::channel(16);
        let file_hook = FileChangeHook::new().with_early_finish(None, early_tx);
        let agent = AgentBuilder::new(model)
            .dynamic_tools(tools)
            .add_hook(file_hook.clone())
            .build();
        let stream = agent
            .prompt(riglite::message::Message::user("go"))
            .max_turns(2)
            .stream();
        map_agent_stream(stream, vec![early_rx], has_subagent, file_hook)
    }

    #[tokio::test]
    async fn a_cancelled_run_maps_to_stream_cancelled_not_an_error() {
        // A cooperative stop must not look like a provider failure: the
        // core retries those, and a retry after a user cancel would
        // resurrect the turn.
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("hello"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let control = FlowControl::new();
        let agent = riglite::agent::AgentBuilder::new(model)
            .add_hook(LedgerHook::new(control.clone()))
            .build();
        control.cancel();
        let stream = agent.prompt(riglite::message::Message::user("go")).stream();
        let mut mapped = map_agent_stream(stream, Vec::new(), false, FileChangeHook::new());

        let item = mapped.next().await.expect("a terminal item");
        assert!(
            matches!(item, StreamItem::Cancelled { .. }),
            "a cooperative cancel is not an error: {item:?}"
        );
    }

    fn results_named(items: &[StreamItem], name: &str) -> usize {
        items
            .iter()
            .filter(|item| matches!(item, StreamItem::ToolResult { name: n, .. } if n == name))
            .count()
    }

    fn all_results(items: &[StreamItem]) -> usize {
        items
            .iter()
            .filter(|item| matches!(item, StreamItem::ToolResult { .. }))
            .count()
    }

    #[tokio::test]
    async fn fast_tool_result_surfaces_while_slow_tool_still_runs() {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let tools = vec![
            into_dynamic("instant", InstantTool),
            into_dynamic("controlled", ControlledTool::new(release.clone())),
        ];
        let mut stream = agent_stream(batch_model("controlled"), tools, false).await;

        let mut items = Vec::new();
        loop {
            let item = tokio::time::timeout(TIMEOUT, stream.next())
                .await
                .expect("stream stalled before the slow tool started")
                .expect("stream ended before the slow tool started");
            if matches!(&item, StreamItem::ToolStart { name, .. } if name == "controlled") {
                break;
            }
            items.push(item);
        }
        // The slow tool is now blocked on release. The fast tool's result
        // must already be surfaceable — rig only flushes its buffered
        // results once the whole batch settles.
        let early = loop {
            let item = tokio::time::timeout(TIMEOUT, stream.next())
                .await
                .expect("the fast tool's result never surfaced while the slow tool runs")
                .expect("stream ended before the fast result surfaced");
            let fast = matches!(&item, StreamItem::ToolResult { name, .. } if name == "instant");
            items.push(item);
            if fast {
                break true;
            }
        };
        release.notify_one();
        loop {
            let Some(item) = tokio::time::timeout(TIMEOUT, stream.next())
                .await
                .expect("stream stalled before the batch settled")
            else {
                break;
            };
            items.push(item);
        }

        assert!(
            early,
            "the fast tool's result must surface while the slow tool still runs"
        );
        assert_eq!(
            results_named(&items, "instant"),
            1,
            "the buffered duplicate must be dropped"
        );
        assert_eq!(all_results(&items), 2);
        assert!(items.iter().any(
            |item| matches!(item, StreamItem::ToolResult { name, output, ok: true, .. }
                if name == "controlled" && output == "controlled done")
        ));
        assert!(
            items
                .iter()
                .any(|item| matches!(item, StreamItem::Done { text, .. } if text == "done"))
        );
    }

    /// The main agent calling the `subagent` tool maps to `SubagentStart`
    /// (carrying the title and instruction, keyed by the spawning call's id) and its
    /// result surfaces as a regular `ToolResult` of the `subagent` tool.
    #[tokio::test]
    async fn subagent_tool_call_maps_to_subagent_start() {
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call(
                    "call-sub",
                    crate::agent::SUBAGENT_TOOL_NAME,
                    json!({ "title": "Look around", "instruction": "look around" }),
                ),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ]);
        let tools = vec![into_dynamic(crate::agent::SUBAGENT_TOOL_NAME, InstantTool)];
        let mut stream = agent_stream(model, tools, true).await;
        let mut items = Vec::new();
        while let Some(item) = tokio::time::timeout(TIMEOUT, stream.next())
            .await
            .expect("stream stalls")
        {
            items.push(item);
        }
        let start = items
            .iter()
            .find_map(|item| match item {
                StreamItem::SubagentStart {
                    title,
                    instruction,
                    call_id,
                } => Some((title.clone(), instruction.clone(), call_id.clone())),
                _ => None,
            })
            .expect("a SubagentStart item");
        assert_eq!(
            start,
            (
                "Look around".to_string(),
                "look around".to_string(),
                "call-sub".to_string(),
            )
        );
        assert!(
            !items
                .iter()
                .any(|item| matches!(item, StreamItem::ToolStart { .. })),
            "the spawn is not announced as a plain tool call: {items:?}"
        );
        assert!(
            items.iter().any(|item| matches!(
                item,
                StreamItem::ToolResult {
                    name,
                    output,
                    ok: true,
                    parent: None,
                    ..
                } if name == crate::agent::SUBAGENT_TOOL_NAME && output == "instant done"
            )),
            "the spawn's result is the subagent tool's tool result: {items:?}"
        );
    }

    #[tokio::test]
    async fn subagent_call_surfaces_as_subagent_start_and_regular_result() {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let tools = vec![
            into_dynamic("instant", InstantTool),
            into_dynamic(
                crate::agent::SUBAGENT_TOOL_NAME,
                ControlledTool::new(release.clone()),
            ),
        ];
        let mut stream =
            agent_stream(batch_model(crate::agent::SUBAGENT_TOOL_NAME), tools, true).await;

        let mut items = Vec::new();
        loop {
            let item = tokio::time::timeout(TIMEOUT, stream.next())
                .await
                .expect("stream stalled before the subagent tool started")
                .expect("stream ended before the subagent tool started");
            if matches!(&item, StreamItem::SubagentStart { .. }) {
                items.push(item);
                break;
            }
            items.push(item);
        }
        // The subagent tool is blocked on release; the fast tool's result
        // must already be surfaceable.
        loop {
            let item = tokio::time::timeout(TIMEOUT, stream.next())
                .await
                .expect("the fast tool's result never surfaced while the subagent tool runs")
                .expect("stream ended before the fast result surfaced");
            let fast = matches!(&item, StreamItem::ToolResult { name, .. } if name == "instant");
            items.push(item);
            if fast {
                break;
            }
        }
        release.notify_one();
        loop {
            let Some(item) = tokio::time::timeout(TIMEOUT, stream.next())
                .await
                .expect("stream stalled while the batch settles")
            else {
                break;
            };
            items.push(item);
        }

        let started: Vec<_> = items
            .iter()
            .filter(|item| matches!(item, StreamItem::SubagentStart { .. }))
            .collect();
        assert_eq!(started.len(), 1, "one subagent spawn announced");
        assert!(matches!(
            started[0],
            StreamItem::SubagentStart { call_id, .. } if call_id == "call-controlled"
        ));
        // The spawn's own result is a regular tool result of the
        // `subagent` tool, surfaced early, with no parent tag.
        assert_eq!(results_named(&items, crate::agent::SUBAGENT_TOOL_NAME), 1);
        assert!(items.iter().any(|item| matches!(
            item,
            StreamItem::ToolResult {
                name,
                output,
                ok: true,
                parent: None,
                ..
            } if name == crate::agent::SUBAGENT_TOOL_NAME && output == "controlled done"
        )));
        assert_eq!(results_named(&items, "instant"), 1);
        assert!(
            items
                .iter()
                .any(|item| matches!(item, StreamItem::Done { text, .. } if text == "done"))
        );
    }

    #[tokio::test]
    async fn worker_internal_tool_results_surface_early() {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let tools = vec![
            into_dynamic("instant", InstantTool),
            into_dynamic("controlled", ControlledTool::new(release.clone())),
        ];
        let (activity_tx, mut activity_rx) = tokio::sync::mpsc::channel(64);
        let file_hook = FileChangeHook::new()
            .with_early_finish(Some("spawn-7".to_string()), activity_tx.clone());
        let agent = AgentBuilder::new(batch_model("controlled"))
            .dynamic_tools(tools)
            .add_hook(file_hook.clone())
            .build();
        let usage = std::sync::Arc::new(std::sync::Mutex::new(crate::TokenUsage::default()));
        let runner = tokio::spawn(run_worker_agent(
            agent,
            "spawn-7",
            riglite::message::Message::user("task"),
            activity_tx,
            usage,
            2,
            None,
            file_hook,
        ));

        // The worker's activity is a single FIFO channel: the batch's
        // start items surface before any tool runs, so break once the
        // slow tool starts, then observe the fast tool's result while
        // the slow tool is still blocked.
        let mut items = Vec::new();
        loop {
            let item = tokio::time::timeout(TIMEOUT, activity_rx.recv())
                .await
                .expect("stream stalled before the slow tool started")
                .expect("activity channel closed before the slow tool finished");
            if matches!(&item, StreamItem::ToolStart { name, .. } if name == "controlled") {
                break;
            }
            items.push(item);
        }
        loop {
            let item = tokio::time::timeout(TIMEOUT, activity_rx.recv())
                .await
                .expect("the fast tool's result never surfaced while the slow tool runs")
                .expect("activity channel closed before the fast result surfaced");
            let fast = matches!(&item, StreamItem::ToolResult { name, .. } if name == "instant");
            items.push(item);
            if fast {
                break;
            }
        }
        let early = true;
        release.notify_one();
        loop {
            let Some(item) = tokio::time::timeout(TIMEOUT, activity_rx.recv())
                .await
                .expect("stream stalled while the batch settles")
            else {
                break;
            };
            items.push(item);
        }
        let result = runner.await.unwrap().expect("worker run ok");

        assert_eq!(result, "done");
        assert!(
            early,
            "the fast tool's result must surface while the slow tool still runs"
        );
        assert_eq!(
            results_named(&items, "instant"),
            1,
            "the buffered duplicate must be dropped"
        );
        assert_eq!(results_named(&items, "controlled"), 1);
        for name in ["instant", "controlled"] {
            assert!(items.iter().any(
                |item| matches!(item, StreamItem::ToolResult { name: n, parent: Some(w), .. }
                    if n == name && w == "spawn-7")
            ));
        }
        // The inner reply's text streams out too, tagged with the spawn.
        assert!(items.iter().any(|item| matches!(
            item,
            StreamItem::Delta { text, parent: Some(w) }
                if text.contains("done") && w == "spawn-7"
        )));
    }
}

/// A custom model the catalog does not list runs on a fallback request
/// budget, but that guess must not drive the measured compaction stop:
/// otherwise a turn that outgrows the guessed window on its first prompt is
/// cut for compaction after only a few tool rounds, before the model's real
/// limit is anywhere in sight. With the trigger off, rig stubs the oldest
/// tool results to fit the budget and the turn finishes.
#[tokio::test]
async fn an_unknown_window_does_not_cut_a_tool_turn_for_compaction() {
    use crate::tool::{Tool, ToolContext, ToolExecutionError, ToolOutput, into_dynamic};
    use riglite::completion::Usage;
    use riglite::message::Message;
    use riglite::test_utils::{MockCompletionModel, MockStreamEvent, mock_final};

    struct BulkTool;

    impl Tool for BulkTool {
        const NAME: &'static str = "bulk";
        type Args = serde_json::Value;
        type Output = ToolOutput;
        type Error = ToolExecutionError;

        fn description(&self) -> String {
            "returns a large result".to_string()
        }

        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}})
        }

        async fn call(
            &self,
            _ctx: &mut ToolContext,
            _args: Self::Args,
        ) -> std::result::Result<Self::Output, Self::Error> {
            // Over the per-result cap, so the stored result still leaves
            // room for the stub rewrite older rounds get trimmed to.
            Ok::<ToolOutput, ToolExecutionError>(ToolOutput::text("x".repeat(30_000)))
        }
    }

    fn usage(input: u64) -> Usage {
        Usage::new()
            .input_tokens(input)
            .output_tokens(1)
            .total_tokens(input + 1)
    }

    fn tool_turn(input: u64) -> Vec<MockStreamEvent> {
        vec![
            MockStreamEvent::tool_call("call", "bulk", json!({})),
            MockStreamEvent::FinalResponse(mock_final(usage(input))),
        ]
    }

    let mut turns: Vec<Vec<MockStreamEvent>> = Vec::new();
    for input in [5_000, 10_000, 20_000, 35_000, 60_000, 90_000, 120_000] {
        turns.push(tool_turn(input));
    }
    turns.push(vec![
        MockStreamEvent::text("done"),
        MockStreamEvent::FinalResponse(mock_final(usage(50_000))),
    ]);
    let model = MockCompletionModel::from_stream_turns(turns).erase();

    // The fallback request window, with the compaction trigger disabled
    // the way an unlisted model's budget carries it.
    let window = 128_000;
    let budget = crate::ContextBudget::new(window)
        .with_trigger_window(0)
        .reserved(crate::reserve(window, 0))
        .tail(crate::tail_budget(window, 0))
        .per_result(4_000)
        .allow_drop(false)
        .prune(true);
    let agent = agent_with_tools(
        model,
        None,
        vec![into_dynamic("bulk", BulkTool)],
        Some(budget),
        None,
        FileChangeHook::new(),
        None,
        None,
    );
    let spec = crate::TurnSpec {
        max_turns: Some(usize::MAX),
        ..crate::TurnSpec::new()
    };
    let mut stream = agent.prompt(Message::user("go")).spec(spec).stream();
    let mut output = None;
    let mut tool_results = 0;
    while let Some(item) = stream.next().await {
        match item {
            Ok(riglite::agent::RunEvent::ToolResult { .. }) => tool_results += 1,
            Ok(riglite::agent::RunEvent::Done(response)) => output = Some(response.output()),
            Ok(_) => {}
            Err(error) => panic!("the turn was stopped early: {error}"),
        }
    }
    assert_eq!(tool_results, 7, "every scripted tool call ran");
    assert_eq!(
        output.as_deref(),
        Some("done"),
        "the turn reached its final answer instead of stopping for compaction"
    );
}

/// A tool result carrying an image reaches the next model request with the
/// image block intact: the per-result cap measures its text, never the
/// image's serialized base64.
#[tokio::test]
async fn a_tool_result_image_reaches_the_next_request() {
    use crate::tool::{Tool, ToolContext, ToolExecutionError, ToolOutput, into_dynamic};
    use riglite::message::{ImageMediaType, Message, ToolResultContent, UserContent};
    use riglite::test_utils::{MockCompletionModel, MockStreamEvent};

    struct ShotTool;

    impl Tool for ShotTool {
        const NAME: &'static str = "shot";
        type Args = serde_json::Value;
        type Output = ToolOutput;
        type Error = ToolExecutionError;

        fn description(&self) -> String {
            "returns an image".to_string()
        }

        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}})
        }

        async fn call(
            &self,
            _ctx: &mut ToolContext,
            _args: Self::Args,
        ) -> std::result::Result<Self::Output, Self::Error> {
            ToolOutput::content(vec![
                ToolResultContent::text("Returned image shot.png: image/png, 150 KB"),
                ToolResultContent::image_base64(
                    "a".repeat(200_000),
                    Some(ImageMediaType::PNG),
                    None,
                ),
            ])
        }
    }

    let model = MockCompletionModel::from_stream_turns([
        vec![
            MockStreamEvent::tool_call("call-shot", "shot", json!({})),
            MockStreamEvent::final_response_with_default_usage(),
        ],
        vec![
            MockStreamEvent::text("I saw the image."),
            MockStreamEvent::final_response_with_default_usage(),
        ],
    ]);
    // A 16k-character per-result cap: the image's base64 alone is far larger,
    // so the cap used to rewrite the result to truncated JSON text.
    let window = 128_000;
    let budget = crate::ContextBudget::new(window)
        .with_trigger_window(0)
        .reserved(crate::reserve(window, 0))
        .tail(crate::tail_budget(window, 0))
        .per_result(4_000)
        .allow_drop(false)
        .prune(false);
    let agent = agent_with_tools(
        model.clone().erase(),
        None,
        vec![into_dynamic("shot", ShotTool)],
        Some(budget),
        None,
        FileChangeHook::new(),
        None,
        None,
    );
    let spec = crate::TurnSpec {
        max_turns: Some(usize::MAX),
        ..crate::TurnSpec::new()
    };
    let mut stream = agent
        .prompt(Message::user("look at shot.png"))
        .spec(spec)
        .stream();
    while let Some(item) = stream.next().await {
        if let Err(error) = item {
            panic!("the turn failed: {error}");
        }
    }
    let requests = model.requests();
    assert_eq!(requests.len(), 2, "one tool-call turn and the final answer");
    let image = requests[1]
        .chat_history
        .iter()
        .find_map(|message| match &**message {
            Message::User { content } => content.iter().find_map(|item| match item {
                UserContent::ToolResult(result) => {
                    result.content.iter().find_map(|block| match block {
                        ToolResultContent::Image(image) => Some(image),
                        _ => None,
                    })
                }
                _ => None,
            }),
            _ => None,
        })
        .expect("the tool-result image rides in the next request");
    assert_eq!(image.media_type, Some(ImageMediaType::PNG));
    assert_eq!(
        image.data,
        riglite::message::DocumentSourceKind::base64("a".repeat(200_000))
    );
}
