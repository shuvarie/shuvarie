---
name: rig
description: >-
  You are an expert in Rig, the Rust library for building scalable, modular, and
  ergonomic LLM-powered applications. You help developers wire up provider
  clients (OpenAI, Anthropic, Gemini, Ollama, and 20+ others) built as configs
  on wires and transports, set typed generation and per-provider options against
  a model catalog, build agents with tools and RAG context, drive runs with
  AgentRunner streams, extract typed structured output, manage conversation
  memory, and hook the agent loop for guardrails and approvals.
  This skill covers the vendored `riglite` fork (upstream Rig 0.48, one crate:
  `use riglite::…`) as used by the `shuvarie-llm` crate, with `shuvarie-decision`
  on its `typesafeai` feature. The authoritative API reference is the vendored
  source at `vendor/riglite/src/`; upstream docs at https://rig.rs/docs.
license: MIT
metadata:
  author: shuvarie
  version: 0.48.2
  category: Backend Development
  tags:
    - rust
    - llm
---

# Rig — LLM-Powered Applications in Rust

Rig is a Rust library for building LLM-powered applications and agents. It gives you unified abstractions over **model providers** (OpenAI, Anthropic, Gemini, Ollama, and 20+ others), **tools**, **memory**, and **vector stores / RAG**, so you can wire up an agent in a few lines and scale to a production system without changing frameworks.

This project (`shuvarie`) uses the **`riglite` fork of upstream Rig 0.48.2** — one package, one library, both named `riglite`, so every import is `use riglite::…` (`crates/llm/Cargo.toml` takes it as a path dependency on `./vendor/riglite`, and `crates/decision` uses the same crate with its `typesafeai` feature). Unlike upstream 0.46, where the contracts and the agent runtime were separate packages (`riglite`, `riglite`, `riglite (the `reqwest` feature)`, …), `riglite` is a single crate: providers, the agent runtime, memory, the conversation store and the vector-store contracts are modules here, and each concern that used to be its own package is a feature (`reqwest`, `rustls`, `typesafeai`, `rmcp`, `pdf`, …). The fork differs from upstream only in its tool-batch scheduling (a single `tool_concurrency` bound that lets a tool opt out) and in each tool call learning its own call id. The `shuvarie-llm` crate is a thin wrapper over it that exposes a `ProviderKind`-keyed `ProviderClient` (`selune::ProviderType` + an optional `selune::Dialect`) dispatching onto seven client families, plus model listing, embeddings, worker agents, and a streaming completion API; the root binary never names `riglite` directly (see `AGENTS.md`).

> **What 0.44 gives you**
> 1. **Provider clients are named per provider** (`openai::OpenAI`, `anthropic::Anthropic`, `gemini::Gemini`, `ollama::Ollama`, `cohere::Cohere`, `voyageai::VoyageAi`) and built from **configs**: `OpenAIConfig::new(key).client()` / `Config::from_env()?.client()` / `.connect(http)`. OpenAI-shaped **vendors** (Groq, Together, DeepSeek, Copilot, …) are *dialects*: their modules expose constructors that return the shared `OpenAI` client on their dialect (e.g. `openai::wire::GROQ`, `copilot::DIALECT`), so an OpenAI- or Anthropic-shaped client covers all of them. 0.44 harmonized the per-provider constructor story (Anthropic dialect, Bedrock builder, Vertex errors); **0.45 finished the job — Copilot lost its own client and is now purely a dialect**.
> 2. **Typed generation options** — `GenerationOptions` (`reasoning`, `cache`, `service_tier`, `verbosity`, `parallel_tool_calls`, `top_p`, `seed`, `stop`, `on_unsupported`) maps every wire's request-body knobs, and **typed per-provider options** (`ProviderOptions` + each provider's `extension` module) carry what no portable option covers. Precedence, lowest first: **mapped options → `provider_options` → `additional_params`**.
> 3. **A model catalog** — `riglite::catalog::{Catalog, ModelSpec, Pricing}` knows per-model context/output limits, modalities, the reasoning and caching a model takes, and its prices, so `ModelSpec::validate(&options)` refuses an option a model does not take *before anything is sent*, and `Pricing::cost(&usage)` prices a `Usage`.
> 4. **A model is a `Model<Wire, Transport>`** (`riglite::driver::Model`): a wire (what to send: `Chat`, `Responses`, `Messages`, `GenerateContent`, `Embeddings`, …) on a transport (how it travels; the erased shared client by default). Clients build models: `openai.chat("gpt-5")`, `openai.completion("gpt-5")` (the dialect's default completion route — Responses for OpenAI/ChatGPT, chat completions for compat vendors), `anthropic.completion("claude-…")`. A model erases to **`DynModel<Op>`** (`model.erase()`; the agent builder takes `impl Into<DynModel<Completion>>`).
> 5. **Replies are normalized.** Every wire decodes and folds into one `CompletionResponse` (`choice`, `usage`, `origin`, `finish_reason`/`stop`, `error`, `aborted`, `provider_request_id`, `raw`) with typed accessors (`text()`, `reasoning()`, `message()`, `head()`, `tool_calls()`, `extras::<P>()`) and provider extensions on the response too (`ReplyExtras`). `FinishReason` is a closed vocabulary plus `Other(String)`; whether an unknown reason is fatal is the caller's choice (`accept_unknown_finish_reasons`), never silent.
> 6. **Assistant history is item-shaped with provenance**: `Message::Assistant(AssistantMessage { content, origin, stop })`. Reasoning is plain (`AssistantContent::Reasoning(Reasoning)` — the 0.43 `Sealed`/`Issuer` machinery is gone), and identities are typed (`ToolName`, `CallId`).
> 7. **Agent runs are `AgentRunner`s built by `agent.prompt(msg)`** — now generic (`AgentRunner<O = ()>`, with `TypedRun<T> = AgentRunner<TypedOutput<T>>`) so a typed run shares every per-run setter. Configure then drive: `.await` (blocking → `PromptResponse`), `.stream()` (→ `StreamingResult`), or `.run_channel()` (→ `RunEvents`).
> 8. **One error type for a run**: there is no `StreamingError` — a stream is `Result<MultiTurnStreamItem, PromptError>`, and `PromptError::{Provider, Report, Memory, MaxTurns, Cancelled, UnknownToolCall}` covers the loop.
> 9. **Streams are part-based and tool-call arguments stream as they arrive**: `MultiTurnStreamItem::{StreamAssistantItem, ToolCall, ToolExecutionCommitted, ToolResult, CompletionCall, ModelTurnRetried, FinalResponse}`, with `StreamEvent::{Start, Text, Reasoning, Arguments, End}` fragments inside `StreamAssistantItem`. Tool results come back as plain `ToolResult { tool_result }` (0.43's `StreamUserItem`/`StreamedUserContent` are gone).
> 10. **Tools split into `Tool` (contextual) and `PortableTool` (context-free)**; failures are typed end-to-end (no string flattening), `ToolContext` values are serde-backed `ContextValue`s, and malformed tool arguments are offered to the invalid-call hook with bounded retries (`max_consecutive_malformed_tool_calls`).
> 11. **`schemars` v1.0 is required** for `JsonSchema` derives (tool args, structured output); field descriptions are `///` doc comments and the macro is `schemars::schema_for!`.

> **What 0.45 changed** (the deltas this workspace had to absorb — the rest of 0.44's surface above still holds)
> 1. **Copilot is a dialect, not a client.** `copilot::Copilot` / `copilot::CopilotConfig` are gone: build `openai::OpenAIConfig::with_key(&copilot::DIALECT, session_token)` (the dialect derives the API root from the token's `proxy-ep=`, and stamps the editor-identity headers through its `completion_envelope`/`modality_envelope` hooks). Copilot's catalogue keeps its own wire — `Model::new(copilot::model_listing::Models::new(config), http).list()` — because its entries name a vendor and a `capabilities.type`.
> 2. **Auth is a token store, and a client is no longer the thing that authenticates.** `Authenticator::new(source, impl TokenStore + 'static, device_code_handler, allow_device_flow)` — the `Option<PathBuf>` auth-file argument became a store: `MemoryTokenStore` (in-process, what shuvarie uses) or `FileTokenStore::new(dir)` (persisted, native only), or your own `TokenStore`. `Client::authenticate(&authenticator)` does not exist: resolve `authenticator.auth_context(&http).await -> AuthContext { api_key: Secret, account_id, api_base }` and configure it onto the client, or hand the authenticator to `riglite::client::signed_in::SignedInModel`, which re-resolves the credential on every request.
> 3. **Hooks see shared messages.** `CompletionCallEvent::history` is `&[Arc<Message>]`, and `RequestPatch::history` takes anything `Into<Arc<Message>>` (its field is `Option<Vec<Arc<Message>>>`) — the run and every hook share one canonical message value instead of cloning the history per event.
> 4. **Dynamic tools run through `run_with`.** `DynamicTool::execute_with` is `DynamicTool::run_with(&mut ToolContext, Value)` (`execute` stays for a named dispatch on `ToolSet`). `ToolSet::from_dynamic_tools` is gone (loop `add_dynamic_tool`), and `ToolSet::tool_definitions()` now returns `Vec<Arc<ToolDefinition>>`.
> 5. **Crates split.** Memory left `riglite` for its own **`riglite::memory`** crate (sessions, compaction, stores, over `riglite::conversation`); `riglite::transcript` is gone (`invalid_arguments_feedback` moved to `riglite::tool::feedback`); `riglite::bus` became `riglite::handlers` (`Handlers` + `ModelHandle` served inline). `riglite` gained `conversation` (one `Conversation` model: entries, `Change`s, `TurnRecord`s, tool-call/result `pairing`) and `redact`.
> 6. **riglite (the `typesafeai` feature) stopped inventing `total_tokens`.** Its Jev/System One usage reads only what the wire reports (`input_tokens`, `output_tokens`, and OpenRouter's `cost`), so `Usage::total_tokens` is `None` there; shuvarie's `context_footprint` derives a total from the counters.

> **What 0.46 changed** (the deltas this workspace had to absorb — everything above still holds)
> 1. **`serde_json`'s features are the application's again.** `riglite` stopped forcing `preserve_order` and `float_roundtrip` (it forced both through 0.45), so out of the box **JSON object keys sort by name** — including the `properties` of every tool definition's schema and the JSON text inside tool results, prompts and embeddings — and parsing a float can change its low bits. shuvarie states both features itself in the root `Cargo.toml` to keep a request's bytes what they were; drop them and a provider's own key order is lost while `float_roundtrip`-less numbers can round-trip as different text. Rig has no forwarding feature for this; `rig-cassette`/`traffic`, `rig-claude-cloak`, `rig-mcp-client` and BSON-backed stores still enable `preserve_order` (`rig-mongodb` included).
> 2. **Provider-hosted tools are first class.** `ProviderToolDefinition { kind, config }` (`riglite::completion`, `ProviderToolDefinition::new("web_search").with_config(..)`) rides `CompletionRequest::provider_tool(s)`, `RunSpec::provider_tools` and `AgentRunSpec::provider_tools`; they are appended to any raw `additional_params.tools` **after** the function tools, and `TurnPolicy` grew a `hosted` flag so a hosted call is not read as an unknown tool. Nothing shuvarie sets (`additional_params`) carries tools, so this is additive here.
> 3. **A dialect may route by catalog.** `Quirks::routes_by_catalog` (OpenCode Zen only, so far) lets a model's catalog row pick Chat vs Responses in `OpenAiWire::new`, between the `model_route` hook and the dialect's `completion_route`. `config().completion_route()` therefore names a *default*, not the route a given model takes. New `Quirks` fields beside it: `strict_tools_prefix`/`strict_schema` (`StrictSchema::{OpenAi, DeepSeek}` — DeepSeek's strict calling has its own schema rewrite), `session_header`, `short_lived_key`, `catalog_priced`, `reasoning_ciphertext`, `system_role`. Dialect defaults shuvarie reaches are unchanged (`openai::wire::GROQ`, `MOONSHOT`, `MINIMAX`, `DOUBLEWORD`, … stay on the Chat route) — but MiniMax's base URL moved to `https://api.minimax.cn/v1`.
> 4. **Telemetry records the tool definitions sent.** An agent completion span now carries them (`riglite::telemetry::record_tool_definitions`, after dispatch hooks so it shows what actually went out), gated by `record_telemetry_content` as before.
> 5. **The catalog was refreshed** from models.dev (2026-10-30 facts, GPT-6.1 Terra, Terra's Chat tool rule, a 12 h cache) with `catalog::details` split out; `catalog::lookup::edit_distance` is public. Override/lookup rules changed, so a hand-written `from_overrides` file is worth re-validating.
> 6. **Ollama and the MCP client moved on.** Ollama grew a Messages route (its `/api/chat` wire is unchanged); the MCP client shipped as the off-by-default `rig-mcp-client` plugin, so nothing changes for shuvarie's direct `rmcp` use.

Official docs: **Guide** at https://rig.rs/docs (upstream 0.48). The authoritative reference for this repo is the vendored source itself — `vendor/riglite/src/` (heavily documented, and the fork's two changes are visible in `agent/`), with the feature list in `vendor/riglite/Cargo.toml`. For upstream API docs, https://docs.rs/rig/0.48 (the same API under the upstream package name).

## Crate layout

`riglite` is one crate whose modules are the upstream packages:

- contracts (what used to be `riglite`): `catalog`, `wire` (configs, dialects, endpoint wires, `Operation`/`Fold`/`Decoder`), `driver` (`Model`/`DynModel` + transports), `completion` (requests/responses/messages/options/provider-options/history), `conversation` (the one `Conversation` model — entries, `Change`s, `TurnRecord`s, tool-call/result `pairing`), `context` (budgets and the `ContextHook`), `streaming` (part events), `tool` (Tool/PortableTool contracts, contexts, results, `feedback`), `embeddings`, `rerank`, `vector_store`, `model` (listing), `error` (`ProviderError`, `ErrorReport`, `ErrorKind`), `effect` (typed effect bus contracts), `serve`, `redact`, `structured_output`, `observe`, `telemetry`, `http_client`, `ws_client`, `loaders`, and the provider modules under `providers`.
- the agent runtime (what used to be `riglite`): `agent` (`Agent`/`AgentBuilder`, `AgentRunner`, typed hooks, tools registry/server/catalog, `TypedRun`), `run` (the sans-IO run vocabulary: `AgentRun`, `RunSpec`, policy, patch, output mode, streamed-turn assembly), `extractor` (typed extraction), `handlers` (the `Handlers`/`ErasedHandler` table an agent dispatches through), and `runtime` (re-exports the contract modules, like `riglite::core` did).
- `memory` is a module here (sessions, compaction, stores) rather than a separate crate; `checkpoint` holds run checkpoints and the tool journal.
- Integrations and backends are modules behind features (`rmcp`, `pdf`, `epub`, `typesafeai`, `image`, `audio`, `candle`, `fastembed`, …), not separate crates.

```toml
[dependencies]
riglite = { path = "./vendor/riglite", version = "0.48", features = ["typesafeai"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread", "sync"] }
```

Depend on `riglite` (the vendored path dependency), never on upstream `rig` / `riglite` / `riglite`: in this repo the LLM dependency lives in `shuvarie-llm` (the `shuvarie-decision` crate uses the same `riglite` for its System One wire).

> **In this repo there are no macros.** The vendored `riglite` ships no proc-macro crate: there is no
> `#[rig_tool]`, no `#[derive(ContextValue)]` and no `#[derive(Embed)]`. Tools implement
> `riglite::tool::Tool` by hand (`crates/llm/src/tool.rs` holds the `shuvarie-llm` re-exports,
> `crates/core/src/tools/read_file.rs` is a complete tool, `crates/llm/src/file_change.rs` a
> hand-written `ContextValue`). Where a reference file below shows one of those macros, read the
> trait-level equivalent instead.

## Critical Rules

Before writing Rig code in this repo, know these constraints:

- **The root binary never calls `rig` directly.** All provider access goes through `shuvarie-llm` (see `AGENTS.md`). Put LLM/SDK glue in `crates/llm/`, not in the TUI.
- **Library crates use typed errors, not `eyre`.** `shuvarie-llm` defines `LlmError` (thiserror). Don't bubble `anyhow`/`eyre` out of `shuvarie-core` or `shuvarie-llm`; `color-eyre` is binary-only.
- **`shuvarie-llm` must stay side-effect-free w.r.t. the TUI.** Long-running LLM work runs on the spawned core task over `tokio::sync::mpsc`; never `await` inside the TUI loop. The LLM layer exposes async APIs the core task drives.
- **Streaming tokens belong on the core task.** Drive `agent.prompt(..).stream()` on the core task and forward mapped `MultiTurnStreamItem`s to the TUI via the existing channel; do not pull a stream from `handle_event`/`view`.
- **Clients are configs on transports.** Build with `<X>Config::new(key)` / `<X>Config::from_env()` / `OpenAIConfig::with_key(&DIALECT, key)` (+ `.with_base_url(..)`) then `.client()` (shared HTTP client) or `.connect(http)`. `.build()`-style fallible builders are gone.
- **OpenAI-shaped vendors are dialects of one client.** Reach them by dialect when you need a base-URL override: `OpenAIConfig::with_key(&openai::wire::GROQ, key)…` (see `references/providers-and-clients.md` for the full table).
- **Agents are built from models, not clients.** `agent.completion(id).erase()` → `AgentBuilder::new(model)…build()`; there is no `AgentClientExt`/`client.agent(..)`.
- **Options have a fixed precedence**: mapped `GenerationOptions` → `ProviderOptions` → `additional_params`. `additional_params` objects deep-merge key by key into the body and a raw `null` **value** is sent as `null` (an `additional_params` of `null` means "no raw layer"), so raw keys override typed fields.
- **`OnUnsupported::Error` is the default.** An option a model does not take fails the call unless you set `GenerationOptions::on_unsupported(OnUnsupported::Ignore)` or pre-flight with `ModelSpec::validate`/`Catalog`.
- **`agent.prompt(msg)` returns an `AgentRunner` = the run.** Set `.history(..)` (bypasses memory), `.max_turns(..)`, `.tool_concurrency(..)`, `.add_hook(h)`, `.reasoning(..)`, `.provider_option(..)`, …, then `.run()`/`.await` → `Result<PromptResponse, PromptError>` or `.stream()` → `StreamingResult`. Nothing happens until driven.
- **`max_turns` is the total model-call budget** including the initial call and every retry/continuation (1 = initial call only; 0 = no calls). Chained tool calls fail with `PromptError::MaxTurns { max_turns, chat_history, prompt }`.
- **`PromptResponse::output()` is a method returning `String`** (derived from the response's `content`); `messages` is a `Vec<Message>`, not an `Option`. `response.output` does not compile.
- **Message content is `Vec<T>`; assistant turns carry provenance.** `Message::User { content: Vec<UserContent> }`, `Message::Assistant(AssistantMessage { content: Vec<AssistantContent>, origin: Option<Origin>, stop: Option<StopReason> })`. `AssistantContent::Reasoning(Reasoning)` is plain data in 0.44 — `Sealed`/`Issuer` are gone; read `reasoning.text`.
- **`ToolCall`/`ToolResult` correlate through `CallId` and `ToolName`.** `ToolCall { id: CallId, function: ToolFunction { name: ToolName, arguments, .. }, native }`; `ToolResult { call: CallId, name: ToolName, content: Vec<ToolResultContent>, is_error }`. `ToolName` is a newtype (`EmptyToolName` for an empty one), `CallId` renders the provider id or a rig-issued UUID.
- **Tool-context values are typed and serde-backed.** `#[derive(…, riglite::ContextValue)]` (or a manual `KEY`) is required for `ToolContext::insert`/`insert_result`/`result::<T>()`; the latter two return `Result<Option<T>, ToolContextError>`.
- **Tool results are hooked via `on_outcome`, not `on_tool_result`.** `OutcomeEvent` carries `kind`, `outcome: Result<Outcome, ErrorReport>`, `call_id: Option<&CallId>` and `context: Option<&ToolContext>`; rewrite with `OutcomeAction::rewrite_tool_result(..)`. The stack composes outcomes in hook registration order (later hooks see earlier rewrites).
- **`observes(kind)` gates the run lifecycle, the deltas and the dispatch/outcome events.** `HookStack::observes` is the *any* of its hooks, so a hook that returns `false` for `StepEventKind::ToolDispatch` sees no tool-result outcomes, and `false` for a delta means a sibling can still force the call.
- **Malformed tool arguments reach the invalid-call hook, with bounded retries.** `InvalidToolCallReason::MalformedArguments`, `InvalidToolCallContext`, and `InvalidToolCallAction::{Retry, Repair, Skip, Stop, Fail}` are the recovery surface; `max_consecutive_malformed_tool_calls(..)` bounds it and `UnhandledInvalidToolCall` governs unknown/disallowed names.
- **Streaming items are part events plus commit items.** Text/reasoning arrive as `StreamEvent::Text/Reasoning` fragments (and tool-call arguments as `StreamEvent::Arguments`, streamed as they arrive, lossy to assemble); `MultiTurnStreamItem::ToolCall` reports the model's committed calls and `ToolResult { tool_result }` reports their results (the `End` parts are for transcript/replay — count one of the two, not both).
- **A run's stream error is `PromptError`.** `StreamingResult = WasmBoxedStream<'static, Result<MultiTurnStreamItem, PromptError>>`; `StreamingError` and `StreamedUserContent` no longer exist.
- **`Usage` is `Option<u64>` per counter, plus `cost: Option<Cost>`.** Prefer `AddAssign` on `Usage` and `unwrap_or(0)` reads; `Usage::is_reported()` tells whether the provider sent any counter, and the catalog can price a usage.
- **Several enums are `#[non_exhaustive]`**: `CompletionRequest`, and the invalid-tool-call policy types (`InvalidToolCallReason`, `InvalidToolCallContext`, `InvalidToolCallAction`) — match them with a `_` arm and construct them through their constructors.
- **`schemars` v1.0 is required** for `JsonSchema` derives (tool args, structured output). Field descriptions are `///` doc comments; use `schemars::schema_for!(T)`.
- **OpenAI Responses API requires every parameter listed under `required`.** Include a `"required"` array in hand-written tool schemas, or use the macro's `required(...)` helper, or derive from `schemars::JsonSchema` (which marks non-`Option` fields required).
- **Query embeddings must match the stored model.** Vectors from different embedding models are not comparable; use the exact same model id at ingestion and query time. The embedding model is `client.embedding(id, Option<usize>)` → `Model<Embeddings>`.
- **OAuth providers (`chatgpt`, `copilot`) resolve sign-in through `AuthContext`, not a client method.** Build the config (empty credential) and an `Authenticator::new(AuthSource::OAuth, store, DeviceCodeHandler, allow_device_flow)`; then `authenticator.auth_context(&http).await` resolves/refreshes/runs the device flow (a cached credential opens without network) and hands back `{ api_key, account_id, api_base }` to configure the client with. `Client::authenticate` no longer exists; for a credential that must outlive one access token, use `client::signed_in::SignedInModel` instead. Without a device-code handler pass `allow_device_flow: false` for a fast, actionable failure. A pasted static token goes straight into the config.

## Quickstart

```rust
use riglite::completion::CompletionRequest;
use riglite::providers::openai::{self, OpenAI};
use riglite::AgentBuilder;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let openai = OpenAI::new("sk-...");
    let answer = openai
        .completion(openai::GPT_5_2)          // dialect route (Responses for OpenAI)
        .call(CompletionRequest::new("Who are you?"))
        .await?;
    println!("{}", answer.text());           // folded, normalized reply

    let agent = AgentBuilder::new(openai.completion(openai::GPT_5_2))
        .preamble("You are a helpful assistant.")
        .reasoning(riglite::completion::Effort::Low)   // typed generation option
        .build();
    let response = agent.prompt("Who are you?").await?; // .run() folded
    println!("{}", response.output());                  // a method, not a field
    Ok(())
}
```

`#[tokio::main]` needs Tokio's `macros` + `rt-multi-thread` features (or `full`). `Config::from_env()` reads the provider's key var (`OPENAI_API_KEY`, …; Ollama needs none) and its base-URL var where one exists (`OPENAI_BASE_URL`, …).

## The mental model

```
config (dialect-aware) ─→ client ─→ model (wire + transport) ─→ driver call/stream
  OpenAIConfig::with_key(&GROQ, k)   .client()   openai.completion(id)        Model<OpenAiWire>::call/stream/erase()
                                              openai.responses(id)
                                              anthropic.completion(id) → agent runs
```

The flow is always: **config → client → model/agent**. A `Model<W, T>` erases to **`DynModel<Op>`** for storage and agent construction; the agent runtime adds a bus (effects), tools, hooks, memory, and the loop. Companion: every provider operation (`Completion`, `Embedding`, `ModelListing`, `Verify`, rerank/transcription/images/audio) is an `Operation` with request/response types in `riglite::operation`, and the catalog knows which models take which options.

### Layered agent API

| You want… | Use |
|-----------|-----|
| a whole agent loop folded to a final response | `agent.prompt(..).run().await` (or just `.await`) → `Result<PromptResponse, PromptError>` |
| an agent loop as an item stream | `agent.prompt(..).stream()` → `StreamingResult` of `MultiTurnStreamItem` |
| a stream plus a non-blocking event feed | `agent.prompt(..).run_channel()` → `(future, RunEvents)` |
| a conversation carrying caller-owned history | `agent.chat(prompt, &mut history)` (appends committed messages) or `.prompt(..).history(h)` (no write-back) |
| a typed struct instead of a string | `agent.prompt_typed::<T>(..).await?.output` or `ExtractorBuilder::<T>::new(model).build()` |
| per-run overrides (preamble, temperature, options, tools, …) | the `AgentRunner` setters (`.preamble`, `.temperature`, `.options`, `.cache`, …) |
| per-run model routing | `.using_model(label)` / `.using_model_value(model)` + `AgentBuilder::model_route` |
| a raw model call with no loop | `Model::call(CompletionRequest)` / `DynModel<Completion>::call(..)` |
| persisted/resumable runs | `AgentRun` sans-IO state machine + `agent.resume(run)` |

## Feature Decision Tree

Use this to decide which reference file to load:

**Need provider clients, configs/dialects, base URLs, auth (incl. OAuth device flow), capabilities, provider extensions, the model catalog, or the list of supported providers?**
→ Read `references/providers-and-clients.md`

**Need completion requests/responses, `CompletionRequest`, `GenerationOptions`/`ProviderOptions`, `Model`/`DynModel` calls, `Message`/`AssistantMessage`, `Usage`/`Cost`, `FinishReason`, or `ProviderError`?**
→ Read `references/completions.md`

**Need agents, `AgentBuilder`, `agent.prompt(...)`/`AgentRunner`, the agent loop, `max_turns`, `ToolChoice`, context, model routing, or manager-worker?**
→ Read `references/agents.md`

**Need `AgentRunner` per-run controls, `run()` vs `stream()` vs `run_channel()`, `PromptError`, or `AgentRun`/`RunSpec`/`RequestPatch` for durable approval flows?**
→ Read `references/agent-runner.md`

**Need `AgentHook`, per-event actions (`CompletionCallAction`/`ModelTurnAction`/`DispatchAction`/`OutcomeAction`/`InvalidToolCallAction`), malformed-tool-call recovery, guardrails, approvals, or `observes` gating?**
→ Read `references/hooks.md`

**Need tools, the `Tool`/`PortableTool` traits, `DynamicTool`/`new_with_context`, `ToolContext` + `ContextValue`, the `rig_tool` macro, `ToolEmbedding` (dynamic tools), tool servers, or MCP tools?**
→ Read `references/tools.md`

**Need streaming, `.stream()` runs, `MultiTurnStreamItem`, `StreamEvent`/`Item` parts, streamed tool-call arguments, `CallId` correlation, or `stream_to_stdout`?**
→ Read `references/streaming.md`

**Need structured output, `Extractor`/`ExtractorBuilder`, `TypedRun`/`prompt_typed`, `OutputMode`, or `StructuredOutputError`?**
→ Read `references/structured-output.md`

**Need embeddings, `Embed` (derive or manual), `EmbeddingsBuilder`, normalized embedding replies, or `ToolSchema`?**
→ Read `references/embeddings.md`

**Need vector stores, `VectorStoreIndex`, `VectorSearchResult`, `InsertDocuments`, `InMemoryVectorStore`, `dynamic_context`, tool RAG, or `VectorSearchRequest`?**
→ Read `references/rag-and-vector-stores.md`

**Need conversation memory, sessions/stores (`MemoryStore`/`DirStore`/`AsyncStore`), `recent` windowing, or compaction (`CompactionPolicy`/`apply_summary`)?**
→ Read `references/memory.md`

## API Surface (Cheat Sheet)

| Item | Path | Purpose |
|------|------|---------|
| `OpenAI` / `OpenAIConfig` / `Dialect` | `riglite::providers::openai::{OpenAI, OpenAIConfig, wire::*}` | OpenAI-shaped client + config + dialects (`OPENAI`, `OPENROUTER`, `AZURE`, `DEEPSEEK`, `GROQ`, `TOGETHER`, `VENICE`, `MISTRAL`, `MOONSHOT`, `MINIMAX`, `PERPLEXITY`, `HUGGINGFACE`, `HYPERBOLIC`, `MIRA`, `DOUBLEWORD`, `XIAOMIMIMO`, `ZAI`, `LLAMACPP`; xAI is the separate `xai::DIALECT`) |
| `Anthropic` / `AnthropicConfig` | `riglite::providers::anthropic::{Anthropic, AnthropicConfig}` | Messages-format client (base for moonshot/minimax/xiaomi/zai anthropic dialects) |
| `Gemini` / `GeminiConfig` | `riglite::providers::gemini::{Gemini, GeminiConfig}` | generateContent/interactions client |
| `Ollama` / `OllamaConfig` | `riglite::providers::ollama::{Ollama, OllamaConfig}` | local daemon client (optional key); `/v1` chat and native `/api/chat` wires |
| `copilot::DIALECT` / `copilot::auth` / `copilot::model_listing` | `riglite::providers::copilot::{DIALECT, auth, model_listing}` | Copilot is an OpenAI dialect (no client of its own): `OpenAIConfig::with_key(&DIALECT, token)`, its catalogue wire, GitHub/OAuth authenticator |
| `Cohere` / `CohereConfig` | `riglite::providers::cohere::{Cohere, CohereConfig}` | Cohere chat (compatibility and native routes), embeddings |
| `VoyageAi` / `VoyageAiConfig` | `riglite::providers::voyageai::{VoyageAi, VoyageAiConfig}` | embeddings + rerank only |
| `Authenticator` / `AuthSource` / `DeviceCodeHandler` / `TokenStore` | `providers::chatgpt::auth::…`, `providers::copilot::auth::…` | OAuth: `auth_context(&http).await` → `AuthContext`; stores are `MemoryTokenStore` / `FileTokenStore` |
| `ChatGPT dialect` | `riglite::providers::chatgpt` | `DIALECT` + model consts; OpenAI client + `auth_context` for OAuth |
| `SignedInModel` | `riglite::client::signed_in::SignedInModel` | a catalog model whose every request re-resolves the credential (the OAuth way to outlive an access token) |
| Provider extensions | `riglite::providers::<p>::extension::{<P>Ext, <P>Options, <P>Extras}` | typed per-provider request/response options (`OpenAiOptions`, `AnthropicOptions`, `OllamaOptions`, …) |
| `Model` / `DynModel` | `riglite::driver::{Model, DynModel}` | wire + transport; `call`, `stream`, `_observed` twins, `capabilities()`, `erase()` → `DynModel<Op>` |
| `Operation` family | `riglite::operation::{Completion, Embedding, ModelListing, Rerank, Verify, …}` | the `Op` marker parameter; `wire::{Operation, Fold, Decoder, Wire}` back each endpoint |
| `CompletionRequest` | `riglite::completion::CompletionRequest` | portable request (`chat_history`, `tools`, `options`, `provider_options`, `additional_params`, `output_schema`, …); `#[non_exhaustive]` |
| `GenerationOptions` / `ProviderOptions` | `riglite::completion::{GenerationOptions, Reasoning, Effort, CacheRetention, ServiceTier, Verbosity, OnUnsupported, ProviderOptions, ExtensionOptions, ProviderExtension}` | typed request knobs and per-provider sections |
| `CompletionResponse` | `riglite::completion::CompletionResponse` | folded reply: `choice`, `usage`, `origin`, `error`, `aborted`, `raw`; `text()`, `reasoning()`, `message()`, `head()`, `tool_calls()`, `finish_reason()`, `stop()`, `identity()`, `extras::<P>()` |
| `FinishReason` / `StopReason` | `riglite::completion::{FinishReason, StopReason}` | `Stop`/`Length`/`ToolCalls`/`ContentFilter`/`Other(String)` + `reconcile_with_output`, `truncated_output` |
| `Message` / `AssistantMessage` | `riglite::message::{Message, AssistantMessage}` | `System { content }` / `User { content: Vec<UserContent> }` / `Assistant(AssistantMessage { content, origin, stop })` |
| `AssistantContent` / `UserContent` | `riglite::message::{AssistantContent, UserContent}` | `Text` / `ToolCall(ToolCall)` / `Reasoning(Reasoning)` / `Image` / `Opaque`; `Text` / `ToolResult(ToolResult)` / media |
| `CallId` / `ToolName` | `riglite::message::{CallId, ToolName, EmptyToolName}` | identity newtypes for calls and tools |
| `Usage` / `Cost` | `riglite::completion::{Usage, Cost}` | `Option<u64>` counters + `cost: Option<Cost>`; `is_reported()`, `Add`/`AddAssign` |
| `ProviderError` / `ErrorReport` / `ErrorKind` | `riglite::error::{ProviderError, ErrorReport, ErrorKind}` | transport/JSON/request/response/provider errors, `UnsupportedOption`, `Relayed`, normalized reports |
| `Catalog` / `ModelSpec` / `Pricing` | `riglite::catalog::{Catalog, ModelSpec, Pricing}` | per-model facts + prices; `builtin()`, `resolve("provider/model")`, `validate(&options)`, `Pricing::cost(&usage)` |
| `Agent` / `AgentBuilder` | `riglite::agent::{Agent, AgentBuilder}` | `AgentBuilder::new(model)` (generic over tool state only); preamble/context/tools/hooks/memory/routes/options; always non-model-generic |
| `AgentRunner` | `riglite::agent::AgentRunner<O = ()>` | per-run driver from `agent.prompt(..)`: `.history/.max_turns/.tool_concurrency/.tool_context/.add_hook/.using_model/.temperature/.max_tokens/.options/.reasoning/.cache/.provider_option/.additional_params/.run/.stream/.run_channel` |
| `PromptResponse` | `riglite::agent::PromptResponse` | `usage`, `messages: Vec<Message>`, `completion_calls`, `content`; **`output() -> String`**, `usage()` (`memory_append` is gone in 0.45 — the session `Writer` owns persistence) |
| `TypedRun` / `TypedOutput` / `TypedPromptResponse` | `riglite::agent::{TypedRun, TypedOutput, TypedPromptResponse}` | `TypedRun<T> = AgentRunner<TypedOutput<T>>`; `TypedPromptResponse { output: T, … }` |
| `AgentRun` / `RunSpec` / `RequestPatch` / `OutputMode` | `riglite::run::{AgentRun, RunSpec, RequestPatch, OutputMode, …}` | sans-IO/drivable run vocabulary (durable + resumable); `RUN_FORMAT = 2` |
| `PromptError` | `riglite::completion::PromptError` (defined in `riglite::run::response`) | `Provider(ProviderError)` / `Report(ErrorReport)` / `Memory(MemoryError)` / `MaxTurns { .. }` / `Cancelled { .. }` / `UnknownToolCall { .. }` |
| `AgentHook` / events | `riglite::agent::{AgentHook, HookContext, RunStart, RunSettled, ModelSelection, CompletionCallEvent, ModelTurnFinished, TextDelta, ReasoningDelta, ToolCallDelta, DispatchEvent, OutcomeEvent, StepEventKind, Scratchpad, RunEntry, RunHandle}` | typed methods per boundary returning per-event actions; **event history is `&[Arc<Message>]`** |
| Actions | `…::{RunStartAction, ModelSelectionAction, CompletionCallAction, ModelTurnAction, DispatchAction, OutcomeAction, ObservationAction, InvalidToolCallAction}` | `Continue/Proceed` / `Patch/Rewrite/Select/Retry/Skip/Stop/Repair/Fail` per event |
| Invalid tool calls | `riglite::run::{InvalidToolCallReason, InvalidToolCallContext, InvalidToolCallAction, RetryRequest, UnhandledInvalidToolCall}` | malformed-argument recovery and unknown/disallowed policy (`#[non_exhaustive]` types) |
| `MultiTurnStreamItem` | `riglite::agent::MultiTurnStreamItem` | `StreamAssistantItem(Item<StreamEvent>)` / `ToolCall { tool_call }` / `ToolExecutionCommitted { tool_call }` / `ToolResult { tool_result }` / `CompletionCall(CompletionCall)` / `ModelTurnRetried { turn }` / `FinalResponse(PromptResponse)` |
| `StreamingResult` | `riglite::agent::StreamingResult` | `WasmBoxedStream<'static, Result<MultiTurnStreamItem, PromptError>>` |
| `RunEvents` | `riglite::agent::{RunEvents, RUN_EVENTS_CAPACITY}` | bounded event feed from `run_channel()`; `try_next`, `is_done`, `Stream`/`FusedStream` |
| `StreamEvent` / `Item` / `Part` | `riglite::streaming::{StreamEvent, Item, Part, PartKind, Transcript, SequenceError, Streamed}` | `Start`/`Text`/`Reasoning`/`Arguments`/`End` parts; `Streamed<Op>`/`CompletionStream` with `finish()`/`partial()` |
| `stream_to_stdout` | `riglite::agent::{stream_to_stdout, StreamToStdoutError}` | `(&mut StreamingResult) -> Result<PromptResponse, StreamToStdoutError>` |
| `Tool` / `PortableTool` / `DynamicTool` | `riglite::tool::{Tool, PortableTool, DynamicTool, ToolContext, …}`; `ToolSet` from `riglite::tool` | `const NAME`, `Args`, `Output`, `Error`, `description`, `parameters`, `call`; `DynamicTool::new(name, desc, params, args-only-callback)` / `new_with_context((ctx, args))`, run one with `run_with(&mut ctx, value)` |
| `ToolOutput` / `ToolResult` / `ToolExecutionError` / `ToolErrorKind` | `riglite::tool::{ToolOutput, IntoToolOutput, ToolResult, ToolExecutionError, ToolErrorKind}` | typed tool results and failures with output rendering |
| `ContextValue` | `riglite::tool::ContextValue` (trait) + `#[derive(riglite::ContextValue)]` | typed serde-backed keys for `ToolContext::insert/get/require/insert_result/result/require_result` |
| `rig_tool` (upstream only) | not available in the vendored fork | write the `Tool`/`PortableTool` impl by hand — see `crates/core/src/tools/` |
| `ToolServer` / `ToolServerHandle` / `ToolCatalog` | `riglite::tool::{server, registry, catalog}` | shared mutable tool set via message passing; `agent.tool_server_handle()` |
| `Extractor` / `ExtractorBuilder` | `riglite::extractor::{Extractor, ExtractorBuilder}` | `ExtractorBuilder::<T>::new(model).retries(n).build()`, `extract(..).await?.output` |
| `Embed` (derive / trait) | `#[derive(riglite::Embed)]` / `riglite::embeddings::Embed` | `fn embed(&self, &mut TextEmbedder) -> Result<(), EmbedError>` |
| `EmbeddingsBuilder` | `riglite::embeddings::EmbeddingsBuilder` | `.new(model: impl Into<DynModel<op::Embedding>>)` / `.document(s)?` / `.build().await?` |
| `Embedding` / `EmbeddingResponse` | `riglite::embeddings::{Embedding, EmbeddingResponse}` | normalized embedding reply + `vec` |
| `VectorStoreIndex` / `VectorSearchResult` | `riglite::vector_store::{VectorStoreIndex, VectorSearchResult, VectorSearchIdResult, InsertDocuments}` | `top_n(req)` → `Vec<VectorSearchResult<T>> { score, id, document }`; `top_n_ids` → ids only |
| `InMemoryVectorStore` | `riglite::vector_store::in_memory_store::InMemoryVectorStore` | `from_documents`/`from_documents_with_ids`/`…_with_id_f`, `.index(model)` |
| `VectorSearchRequest` | `riglite::vector_store::request::VectorSearchRequest` | typestate builder: `.builder().query(..).samples(n).build()` |
| `AsyncStore` / `MemoryStore` / `DirStore` / `Session` / `Writer` | `rig_memory::{AsyncStore, MemoryStore, DirStore, Session, Writer, load, save}` | where a session is kept (moved out of `riglite` in 0.45); wired via `AgentBuilder::memory(store).conversation(log)` |
| `Conversation` / `Change` / `pairing` | `riglite::conversation::{Conversation, Entry, Change, TurnRecord, pairing}` | one conversation model for all of rig: stable entry ids, edits as changes, tool call/result pairing |
| `recent` | `rig_memory::recent::{Recent, LastMessages, TokenBudget, view}` | which newest messages a request sends (`view` keeps every kept result after its call) |
| `CompactionPolicy` / `apply_summary` | `rig_memory::{CompactionPolicy, apply_summary, undo_summary, Summarizer}` | managed forgetting: summarize, clear old tool outputs, roll summaries forward |
| `test_utils` | `riglite::test_utils` / `riglite::test_utils` (feature `test-utils`) | mock completion models/embeddings/memory/relay plus streaming and trace conformance helpers |
| `schemars` / `serde` / `serde_json` | `riglite::{schemars, serde, serde_json}` | re-exports so macro-generated code resolves through rig; **schemars v1.0** |

## Provider List (riglite 0.46)

Modules under `riglite::providers::*`, each with its own client/section unless marked: `openai` (`OpenAI`), `anthropic` (`Anthropic`), `gemini` (`Gemini`), `ollama` (`Ollama`), `cohere` (`Cohere`), `voyageai` (`VoyageAi`, embeddings/rerank only), `copilot` (dialect + auth + its own catalogue wire — the client is `openai::OpenAI`), `chatgpt` (dialect + auth — the client is `openai::OpenAI`), `azure` (OpenAI-shaped resource routing — client is `openai::OpenAI`), and OpenAI/Anthropic-shaped **vendors** whose constructors build the shared client: `deepseek`, `doubleword`, `groq`, `huggingface`, `hyperbolic`, `llamacpp`, `minimax`, `mira`, `mistral`, `moonshot`, `openrouter`, `perplexity`, `together`, `venice`, `xai` (`xai::DIALECT`), `xiaomimimo`, `zai`. `providers::registry::ProviderRef` builds clients from data when the provider is chosen programmatically.

OpenAI-compatible vendors are reachable generically via `OpenAIConfig::with_key(&openai::wire::<DIALECT>, key).with_base_url(url).client()` when you need an endpoint override.

## Conventions for This Repo

- **Import shape**: `use riglite::providers::{openai, anthropic, gemini, ollama, …};` / `use riglite::agent::{AgentBuilder, …};` inside `shuvarie-llm` only. The root binary never imports `rig`.
- **Provider abstraction**: `shuvarie-llm` collapses rig's per-provider client types into its own `ListImpl` enum (7 client families + the OAuth-pending gate) keyed by `shuvarie_llm::ProviderKind` — the Selune protocol kind plus an optional vendor dialect (Selune 0.4 folds the OpenAI-compatible vendors under `openai-compat` + `dialect`); the TUI never names a provider concretely. Follow that boundary for any new provider.
- **Typed errors**: `shuvarie-llm` uses `thiserror`; map rig's `ProviderError`/`PromptError`/`StructuredOutputError` into `LlmError::Provider`/`LlmError::Model` rather than bubbling them.
- **No comments** unless explicitly requested (project-wide convention; `cargo fmt` defaults; empty `rustfmt.toml`).
- **Lint gate**: `cargo fmt --check` and `cargo clippy --all-targets` must pass before a change is considered done.

## Common Pitfalls

1. **Calling `rig` from the root binary** — go through `shuvarie-llm` so the TUI stays provider-agnostic and the core task owns the async work.
2. **Awaiting a stream on the TUI thread** — drive `agent.prompt(..).stream()` on the core task and forward mapped items over `mpsc` to the TUI.
3. **Reading `response.output` as a field** — since 0.44 it is `output()`, a method returning `String`; `messages` is a `Vec<Message>`, not an `Option`.
4. **Forgetting `max_turns` on multi-tool prompts** — it is the *total* model-call budget (1 = initial only); chained tool calls fail with `PromptError::MaxTurns`.
5. **Double-appending history with `chat`** — `chat(prompt, &mut history)` already appends the committed turn (including tool calls/results). `.history(..)` on a runner does NOT (it only seeds the input — the committed messages come back on `PromptResponse.messages`).
6. **Mixing embedding models** — query embeddings must come from the exact same model id used to embed the stored documents.
7. **Hand-writing tool `required` arrays wrong for OpenAI** — the Responses API requires every input parameter under `required`; use `schemars::JsonSchema` (non-`Option` fields are required) or the macro's `required(...)`.
8. **Looking for `client.agent(..)` / `CompletionModel` / `EmbeddingsClient` / `StreamingError` / `StreamedUserContent`** — all gone. Build `AgentBuilder::new(model.erase())`, take stream errors as `PromptError`, and read tool results from `MultiTurnStreamItem::ToolResult { tool_result }`.
9. **Using `OneOrMany` or `Message::Assistant { id, content }`** — gone. Message content is `Vec<T>`, and assistant turns are `Message::Assistant(AssistantMessage { content, origin, stop })` (`AssistantMessage::new(..)` when hand-building).
10. **Reaching for `Sealed<Reasoning>` / `Issuer`** — gone in 0.44; `AssistantContent::Reasoning(Reasoning)` is plain data (`text`, `redacted`, `native`), and streaming reasoning is plain fragments.
11. **Storing bare values in `ToolContext`** — `insert_result(5u64)` does not compile; values are `ContextValue`s (typed + serde + a stable `KEY`), and both `insert_result`/`result::<T>()` return `Result`.
12. **Matching `on_tool_result` / `ToolResultAction` / `internal_call_id`** — gone. Use `on_outcome` + `OutcomeEvent.call_id`/`tool_result()` + `OutcomeAction::rewrite_tool_result`, and correlate stream items via `CallId` (`tool_call.id` ↔ `tool_result.call`).
13. **Counting streamed tool calls twice** — `MultiTurnStreamItem::ToolCall` reports the committed model calls while `StreamEvent::End` parts are for transcript/replay; count one. Likewise, tool-call arguments arriving as `StreamEvent::Arguments` are partial and lossy to assemble. A `ToolExecutionCommitted` is not a start notification; the whole batch surfaces together.
14. **Assuming `from_env()` works without the API key env var** — each provider reads a specific var (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `COHERE_API_KEY`, …); Ollama needs none.
15. **Using `schemars` 0.8 idioms** — v1.0 is required; descriptions are `///` doc comments and the macro is `schemars::schema_for!`.
16. **Building `riglite (the `reqwest` feature)`-backed clients without the `reqwest` feature** — `Config::…client()` is behind `riglite/reqwest`; without it you must `.connect(http)` with an HTTP transport of your own.
17. **Assuming `observes()` only gates outcomes** — since 0.44 a hook that returns `false` for `StepEventKind::ToolDispatch` stops seeing tool results, and the same gate covers the run lifecycle and delta events.
18. **Setting a typed option the model does not take** — `OnUnsupported::Error` is the default, so the call fails; validate with `ModelSpec::validate` (or the catalog) or opt into `OnUnsupported::Ignore`.
19. **Expecting `additional_params` to be replaced wholesale** — it now deep-merges into the body and raw keys beat typed options (precedence: mapped options → `provider_options` → `additional_params`).
20. **Reaching for `#[non_exhaustive]` types with an exhaustive `match`** — `CompletionRequest` and the invalid-tool-call policy types require a `_` arm.
21. **Ignoring malformed tool arguments** — they reach `on_invalid_tool_call` (`InvalidToolCallReason::MalformedArguments`) and are subject to `max_consecutive_malformed_tool_calls`; the default path answers the call with corrective feedback (`riglite::tool::feedback::invalid_arguments_feedback`) rather than failing the run.
22. **Reaching for `Client::authenticate` / `CopilotConfig` / `DynamicTool::execute_with` / `ToolSet::from_dynamic_tools`** — gone since 0.45. Resolve an `AuthContext` instead, build Copilot as `OpenAIConfig::with_key(&copilot::DIALECT, ..)`, run a dynamic tool with `run_with`, and register dynamic tools one by one with `add_dynamic_tool`.
23. **Cloning the history in a hook** — hooks take `&[Arc<Message>]`; clone the `Arc`, never the message.
24. **Expecting `riglite::memory`** — memory lives in the `riglite::memory` crate (since 0.45), and `riglite::transcript` is `riglite::tool::feedback`.
25. **Leaving `serde_json`'s features to rig** — since 0.46 rig forces neither `preserve_order` nor `float_roundtrip`, so an outgoing request's key order and number text are only stable if the application asks for them (see "What 0.46 changed").

## External Resources

- **Rig website / guide**: https://rig.rs/docs
- **Rig API docs (0.46)**: `vendor/riglite/src/` (the vendored source is the API reference; upstream docs at https://rig.rs/docs)
- **GitHub**: https://github.com/0xPlaygrounds/rig
- **Examples**: https://github.com/0xPlaygrounds/rig/tree/main/examples
- **awesome-rig**: https://github.com/0xPlaygrounds/awesome-rig
- **Discord**: https://discord.gg/playgrounds

## Complete File Index

| File | Description |
|------|-------------|
| `SKILL.md` | Main entry point — quickstart, mental model, decision tree, cheat sheet, repo conventions |
| `references/providers-and-clients.md` | Config + wire + transport architecture, per-provider clients & dialects, model-building methods, base URLs, provider extensions, the model catalog, capabilities, `registry::ProviderRef`, the provider table |
| `references/completions.md` | `CompletionRequest`, `GenerationOptions` + `ProviderOptions`, normalized `CompletionResponse`, `FinishReason`/`StopReason`, `Usage`/`Cost`, `Message`/`AssistantMessage`/media, `ToolCall`/`ToolResult`, history shaping, `ProviderError`/`ErrorReport` |
| `references/agents.md` | `Agent`/`AgentBuilder` (models, preamble, context, tools, routes, memory, options), `agent.prompt(..)` → `AgentRunner`, the loop, `max_turns`, `ToolChoice`, manager-worker, `chat()` history write-back |
| `references/agent-runner.md` | `AgentRunner<O>` per-run controls, `run()`/`stream()`/`run_channel()`, `PromptError`, `AgentRun`/`RunSpec`/`RequestPatch`/`OutputMode` sans-IO state machine |
| `references/hooks.md` | `AgentHook` typed methods + per-event action enums, `RequestPatch`, invalid-tool-call recovery, `observes` gating, `HookStack` composition, non-exhaustive policy types |
| `references/tools.md` | `Tool`/`PortableTool`, `DynamicTool` (`new` vs `new_with_context`), `ToolContext` + `ContextValue`, typed `ToolResult`/`ToolExecutionError`, `rig_tool`, `ToolEmbedding` + `ToolSet`, tool servers, tool RAG, MCP |
| `references/streaming.md` | `.stream()` runs, `MultiTurnStreamItem`, core `Item`/`Part`/`StreamEvent` parts, streamed tool-call arguments, `CallId` correlation, `RunEvents`, `stream_to_stdout` |
| `references/structured-output.md` | shared `structured_output` policy, `OutputMode`, `Extractor`/`ExtractorBuilder`, `TypedRun`/`TypedPromptResponse`, schema/reprompt loop, `StructuredOutputError` |
| `references/embeddings.md` | `Embed` derive + manual impl, `TextEmbedder`, `EmbeddingsBuilder`, normalized embedding replies and width checks, tool-RAG `ToolSchema` |
| `references/rag-and-vector-stores.md` | RAG phases, `VectorStoreIndex`/`VectorSearchResult`, `InsertDocuments`, `InMemoryVectorStore`/LSH, `dynamic_context(n, index)`, `VectorSearchRequest`/filters, tool RAG, stores |
| `references/memory.md` | session stores (`MemoryStore`/`DirStore`/`AsyncStore`), `Session`/`Writer`/`load`/`save`, `recent` windowing, `CompactionPolicy`/`apply_summary`, memory via `AgentBuilder::memory(store).conversation(log)`, long-term memory |
