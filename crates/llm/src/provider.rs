use futures_util::StreamExt;
use selune::{Dialect, ProviderType};
use std::sync::Arc;

use riglite::driver::DynModel;
use riglite::message::CallId;
use riglite::operation::{Completion, Embedding};
use riglite::providers::{anthropic, chatgpt, cohere, copilot, gemini, ollama, openai, voyageai};

use crate::auth::DeviceCodeHandler;
use crate::flow::{FlowControl, LedgerHook};
use crate::message::ChatMsg;
use crate::stream::{StreamItem, StreamStream};
use crate::tool::{DynamicTool, FileChangeHook};
use crate::{LlmError, Result};

mod build;
mod oauth;
mod stream_map;
#[cfg(test)]
mod tests;

use self::build::*;
use self::oauth::*;
use self::stream_map::*;

/// A streamed run plus the handle that controls it.
///
/// The stream is what the core already consumes; the control lets the run loop
/// stop the run at a boundary (and see what it recorded) instead of aborting
/// the task.
pub struct ControlledStream {
    pub stream: StreamStream,
    pub control: FlowControl,
}

/// The transport a provider connection streams on: the protocol kind plus the
/// optional vendor dialect. Selune 0.4 folds the OpenAI-compatible vendors
/// (`deepseek`, `groq`, `mistral`, …) under `ProviderType::OpenaiCompat`, with
/// `dialect` selecting the vendor flavor; a missing dialect is the generic
/// OpenAI-compatible surface. Config `kind` strings stay one-level: every
/// dialect name parses as this kind too (see the catalog's
/// `parse_provider_kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProviderKind {
    pub r#type: ProviderType,
    pub dialect: Option<Dialect>,
}

impl ProviderKind {
    pub const fn new(r#type: ProviderType, dialect: Option<Dialect>) -> Self {
        Self { r#type, dialect }
    }
}

/// Whether a kind's surface serves embeddings. Protocol capabilities are the
/// transport's own; the `openai-compat` vendor dialects vary, with only the
/// vendors that actually wire `/embeddings` counted (the dialect only matters
/// on `openai-compat`, where it rides).
fn has_embeddings(kind: ProviderKind) -> bool {
    match (kind.r#type, kind.dialect) {
        (
            ProviderType::OpenaiCompat,
            Some(Dialect::Doubleword | Dialect::Mistral | Dialect::Together | Dialect::Venice),
        ) => true,
        (ProviderType::OpenaiCompat, Some(_)) => false,
        (
            ProviderType::Openai
            | ProviderType::OpenaiCompat
            | ProviderType::Openrouter
            | ProviderType::Google
            | ProviderType::Ollama
            | ProviderType::Vercel
            | ProviderType::Copilot
            | ProviderType::Azure
            | ProviderType::Cohere
            | ProviderType::Llamafile
            | ProviderType::Voyageai,
            _,
        ) => true,
        _ => false,
    }
}

/// Whether a kind's surface serves a model listing. As with embeddings, the
/// listed `openai-compat` vendor dialects wire a `/models` endpoint, and the
/// dialect only matters where it rides.
fn has_model_listing(kind: ProviderKind) -> bool {
    match (kind.r#type, kind.dialect) {
        (
            ProviderType::OpenaiCompat,
            Some(
                Dialect::Deepseek
                | Dialect::Groq
                | Dialect::Minimax
                | Dialect::Mira
                | Dialect::Mistral
                | Dialect::Moonshot
                | Dialect::Venice
                | Dialect::Xiaomimimo,
            ),
        ) => true,
        (ProviderType::OpenaiCompat, Some(_)) => false,
        (
            ProviderType::Openai
            | ProviderType::OpenaiCompat
            | ProviderType::Openrouter
            | ProviderType::Vercel
            | ProviderType::Google
            | ProviderType::Ollama
            | ProviderType::Copilot,
            _,
        ) => true,
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct ProviderClient {
    kind: ProviderKind,
    base_url: Option<String>,
    list: ListImpl,
    /// One-time sign-in gate for the OAuth-backed transports (`chatgpt`,
    /// `copilot` without a credential): `list` is [`ListImpl::Pending`] until
    /// the first use resolves the signed-in client into the gate.
    oauth: Option<OAuthGate>,
}

/// The transports this client dispatches onto, by client type. OpenAI-shaped
/// providers (including every OpenAI-compatible vendor) share one client
/// type; the dialect inside its configuration picks the endpoints.
#[derive(Debug, Clone)]
enum ListImpl {
    OpenAi(Box<openai::OpenAI>),
    Anthropic(anthropic::Anthropic),
    Gemini(gemini::Gemini),
    Ollama(ollama::Ollama),
    /// Copilot is an OpenAI-shaped provider (a dialect on the same client
    /// type), but its catalogue is its own wire: entries name their vendor
    /// and modality where OpenAI names the owner and nothing else.
    Copilot(Box<openai::OpenAI>),
    Cohere(cohere::Cohere),
    Voyageai(voyageai::VoyageAi),
    /// Awaiting first-use sign-in; the gate builds and authenticates the
    /// client, and every operation reads the resolved transport from there.
    Pending,
}

/// The shared reqwest transport rig's clients send through by default — the
/// one `<Config>::client()` builds. The OAuth-backed transports need it
/// before a client exists: `Authenticator::auth_context` sends the token
/// exchange and the refresh through it, and Copilot's catalogue has its own
/// listing wire.
fn shared_http() -> riglite::http_client::DynHttpClient {
    riglite::http_client::reqwest_client::shared()
}

/// Fused text of a multi-turn agent stream. A paragraph break is inserted
/// where a new request's text resumes after tool activity, so the joined
/// string keeps the separation the streaming view shows at the tool gaps
/// (a single-request run stays byte-identical to its deltas).
#[derive(Default)]
struct TurnText {
    text: String,
    resumed: bool,
}

impl TurnText {
    fn tool_called(&mut self) {
        self.resumed = !self.text.is_empty();
    }

    /// Absorb one text delta; returns the text to forward downstream — the
    /// separator travels inside the stream so every accumulator of the turn
    /// (the TUI's blocks, the core task's interruption buffer) joins the
    /// runs identically.
    fn push(&mut self, delta: String) -> String {
        let separator = std::mem::take(&mut self.resumed);
        if separator {
            self.text.push_str("\n\n");
        }
        self.text.push_str(&delta);
        if separator {
            format!("\n\n{delta}")
        } else {
            delta
        }
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn take(&mut self) -> String {
        std::mem::take(&mut self.text)
    }
}

impl ProviderClient {
    /// The selune type of this client's transport — the capability basis for
    /// image attachments (see `shuvarie_llm::Blobs` and the send path).
    pub const fn provider_type(&self) -> selune::ProviderType {
        self.kind.r#type
    }

    /// The transport to operate on, resolving one-time OAuth sign-in when an
    /// OAuth-backed transport is pending (`chatgpt`, `copilot` without a
    /// credential). A cached credential opens without network, an expired one
    /// refreshes, and a missing one runs the interactive device flow through
    /// the device-code callback supplied at build time.
    async fn resolved_list(&self) -> Result<&ListImpl> {
        match &self.oauth {
            Some(gate) => gate.resolved().await,
            None => Ok(&self.list),
        }
    }

    /// Run OAuth sign-in to completion for an OAuth-backed provider (`chatgpt`,
    /// `copilot`). Reuses a cached credential when present and valid, refreshes
    /// an expired one, and otherwise runs the interactive device flow — firing
    /// the device-code callback supplied at build time, which surfaces the
    /// verification URL + user code to the user. Resolves once the client holds
    /// a usable token, so it can be awaited off the update loop. Providers
    /// without OAuth sign-in return an error instead of blocking.
    pub async fn authorize(&self) -> Result<()> {
        if let Some(gate) = &self.oauth {
            return gate.resolved().await.map(|_| ());
        }
        match self.kind.r#type {
            // Already usable: the credential is on the client itself.
            ProviderType::Chatgpt | ProviderType::Copilot => Ok(()),
            _ => Err(LlmError::Provider(format!(
                "{} does not use OAuth sign-in; configure an API key instead",
                self.kind_name()
            ))),
        }
    }

    /// Lowercase kebab-case transport name for user-facing messages.
    fn kind_name(&self) -> &'static str {
        match self.kind.r#type {
            ProviderType::Chatgpt => "chatgpt",
            ProviderType::Copilot => "copilot",
            _ => "this provider",
        }
    }

    pub fn kind(&self) -> ProviderKind {
        self.kind
    }

    pub fn base_url(&self) -> Option<&str> {
        self.base_url.as_deref()
    }

    pub fn supports_embeddings(&self) -> bool {
        has_embeddings(self.kind)
    }

    pub async fn embed(&self, model: &str, dims: usize, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if !self.supports_embeddings() {
            return Err(LlmError::Embedding(
                "provider does not support embeddings".into(),
            ));
        }
        let list = self.resolved_list().await?;
        // Ollama's embedding width is chosen per request; every other
        // provider sizes from the model.
        let ndims = if matches!(self.kind.r#type, ProviderType::Ollama) {
            Some(dims)
        } else {
            None
        };
        let Some(model) = list.embedding_model(model, ndims) else {
            return Err(LlmError::Embedding(
                "provider does not support embeddings".into(),
            ));
        };
        embed_via(model, texts.to_vec()).await
    }

    pub async fn list_models(&self) -> Result<Vec<crate::Model>> {
        if matches!(self.kind.r#type, ProviderType::Chatgpt) {
            return Ok(chatgpt_builtin_models());
        }
        if !has_model_listing(self.kind) {
            return Err(LlmError::Model(
                "provider does not support model listing".into(),
            ));
        }
        let list = self.resolved_list().await?;
        let models = list.list_models().await?;
        Ok(models.data)
    }

    pub async fn run_worker(
        &self,
        req: &crate::agent::WorkerRequest,
    ) -> std::result::Result<String, String> {
        let list = self.resolved_list().await.map_err(|e| e.to_string())?;
        let Some(model) = list.completion_model(&req.model) else {
            return Err("voyageai supports embeddings only, not completions".to_string());
        };
        worker_via(model, req).await
    }

    /// [`Self::stream_controlled`] without the control handle: callers that do
    /// not cancel or inspect the run (workers, tests) keep using this.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream(
        &self,
        model: &str,
        preamble: Option<&str>,
        prompt: &ChatMsg,
        history: &[ChatMsg],
        blobs: &crate::attachment::Blobs,
        tools: Vec<DynamicTool>,
        subagent: Option<crate::agent::SubagentTool>,
        settings: crate::agent::TurnSettings,
    ) -> StreamStream {
        self.stream_controlled(
            model, preamble, prompt, history, blobs, tools, subagent, settings,
        )
        .await
        .stream
    }

    /// Stream a chat turn and hand back the run's control handle alongside it.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_controlled(
        &self,
        model: &str,
        preamble: Option<&str>,
        // The request's own last message: the turn's prompt for a fresh send,
        // or — for a resume — whichever message the interrupted turn's path
        // ended on (tool results, or the reply's own text as an assistant
        // prefill). Its role is preserved, so a resumed request appends nothing
        // the model did not already have.
        prompt: &ChatMsg,
        history: &[ChatMsg],
        // Content bytes for every referenced attachment's sha256 — both the
        // prompt's and history's (see `shuvarie_llm::Blobs`).
        blobs: &crate::attachment::Blobs,
        tools: Vec<DynamicTool>,
        subagent: Option<crate::agent::SubagentTool>,
        settings: crate::agent::TurnSettings,
    ) -> ControlledStream {
        let crate::agent::TurnSettings {
            spec,
            context_budget,
            seed_usage,
            tool_concurrency,
        } = settings;
        let control = FlowControl::new();
        let list = match self.resolved_list().await {
            Ok(list) => list,
            Err(error) => {
                return ControlledStream {
                    stream: Box::pin(futures_util::stream::iter([StreamItem::Error {
                        message: error.to_string(),
                        reason: "Sign-in required".into(),
                    }])),
                    control,
                };
            }
        };
        let Some(model) = list.completion_model(model) else {
            return ControlledStream {
                stream: Box::pin(futures_util::stream::iter([StreamItem::Error {
                    message: "voyageai supports embeddings only, not completions".into(),
                    reason: "Turn error".into(),
                }])),
                control,
            };
        };
        let prompt_msg = crate::message::to_rig_message(prompt, blobs);
        let mut rig_history: Vec<riglite::message::Message> = history
            .iter()
            .map(|msg| crate::message::to_rig_message(msg, blobs))
            .collect();
        // Stale tool output is dropped from the request rather than from storage:
        // it is the largest thing a long session carries, the least likely to still
        // matter, and trivially re-derivable by re-running the call. A view
        // decision, so storage, the pane and a later compaction all keep the full
        // text.
        if let Some(budget) = context_budget
            && budget.allows_prune()
        {
            crate::context_policy::tool_outputs(&mut rig_history, budget.window());
        }
        let mut dynamic = tools;
        let mut receivers: Vec<tokio::sync::mpsc::Receiver<StreamItem>> = Vec::new();
        let mut has_subagent = false;
        if let Some(mut subagent) = subagent {
            // The subagent tool's inner activity (text, reasoning, tool calls)
            // streams over its own channel, merged into the turn stream below.
            if let Some(rx) = subagent.take_activity_receiver() {
                receivers.push(rx);
            }
            has_subagent = true;
            dynamic.push(crate::tool::into_dynamic(
                crate::agent::SUBAGENT_TOOL_NAME,
                subagent,
            ));
        }
        let (early_tx, early_rx) = tokio::sync::mpsc::channel(64);
        let file_hook = FileChangeHook::new().with_early_finish(None, early_tx);
        receivers.push(early_rx);

        let stream = stream_via(
            model,
            preamble,
            dynamic,
            context_budget,
            seed_usage,
            file_hook,
            prompt_msg,
            rig_history,
            receivers,
            has_subagent,
            spec.clone(),
            tool_concurrency,
            control.clone(),
        )
        .await;
        ControlledStream { stream, control }
    }
}

impl ListImpl {
    /// The completion model `id` addresses, erased to the operation the agent
    /// runtime consumes. Each dialect's default completion route applies: the
    /// Responses endpoint for OpenAI and the ChatGPT subscription backend,
    /// chat completions for the OpenAI-compatible vendors and Azure's
    /// deployment routing.
    fn completion_model(&self, id: &str) -> Option<DynModel<Completion>> {
        match self {
            ListImpl::OpenAi(c) => Some(c.completion(id).erase()),
            ListImpl::Anthropic(c) => Some(c.completion(id).erase()),
            ListImpl::Gemini(c) => Some(c.completion(id).erase()),
            ListImpl::Ollama(c) => Some(c.completion(id).erase()),
            ListImpl::Copilot(c) => Some(c.completion(id).erase()),
            ListImpl::Cohere(c) => Some(c.completion(id).erase()),
            ListImpl::Voyageai(_) | ListImpl::Pending => None,
        }
    }

    /// The embedding model `id` addresses, `ndims` wide when the provider
    /// sizes embeddings per request.
    fn embedding_model(&self, id: &str, ndims: Option<usize>) -> Option<DynModel<Embedding>> {
        match self {
            ListImpl::OpenAi(c) => Some(c.embedding(id, ndims).erase()),
            ListImpl::Gemini(c) => Some(c.embedding(id, ndims).erase()),
            ListImpl::Ollama(c) => Some(c.embedding(id, ndims).erase()),
            ListImpl::Copilot(c) => Some(c.embedding(id, ndims).erase()),
            ListImpl::Cohere(c) => Some(c.embedding(id, ndims).erase()),
            ListImpl::Voyageai(c) => Some(c.embedding(id, ndims).erase()),
            ListImpl::Anthropic(_) | ListImpl::Pending => None,
        }
    }

    /// The models this transport serves, every page followed.
    async fn list_models(&self) -> std::result::Result<riglite::model::ModelList, LlmError> {
        match self {
            ListImpl::OpenAi(c) => c
                .list_models()
                .await
                .map_err(|e| LlmError::Model(e.to_string())),
            ListImpl::Anthropic(c) => c
                .list_models()
                .await
                .map_err(|e| LlmError::Model(e.to_string())),
            ListImpl::Gemini(c) => c
                .list_models()
                .await
                .map_err(|e| LlmError::Model(e.to_string())),
            ListImpl::Ollama(c) => c
                .list_models()
                .await
                .map_err(|e| LlmError::Model(e.to_string())),
            // Copilot's catalogue is its own wire (see [`ListImpl::Copilot`]);
            // the OpenAI client it rides on lists nothing itself.
            ListImpl::Copilot(c) => riglite::driver::Model::new(
                copilot::model_listing::Models::new(c.config().clone()),
                shared_http(),
            )
            .list()
            .await
            .map_err(|e| LlmError::Model(e.to_string())),
            ListImpl::Cohere(_) | ListImpl::Voyageai(_) | ListImpl::Pending => Err(
                LlmError::Model("provider does not support model listing".into()),
            ),
        }
    }
}
