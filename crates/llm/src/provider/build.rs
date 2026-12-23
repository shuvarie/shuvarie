use super::*;

/// The rig wire dialect for a Selune vendor dialect: identical vendor names,
/// one-to-one (xAI's dialect lives in its own module). Vendor kinds that are
/// not `openai-compat` variants never reach here.
pub(super) fn wire_dialect(dialect: Dialect) -> &'static openai::wire::Dialect {
    match dialect {
        Dialect::Deepseek => &openai::wire::DEEPSEEK,
        Dialect::Doubleword => &openai::wire::DOUBLEWORD,
        Dialect::Groq => &openai::wire::GROQ,
        Dialect::Huggingface => &openai::wire::HUGGINGFACE,
        Dialect::Hyperbolic => &openai::wire::HYPERBOLIC,
        Dialect::Minimax => &openai::wire::MINIMAX,
        Dialect::Mira => &openai::wire::MIRA,
        Dialect::Mistral => &openai::wire::MISTRAL,
        Dialect::Moonshot => &openai::wire::MOONSHOT,
        Dialect::Perplexity => &openai::wire::PERPLEXITY,
        Dialect::Together => &openai::wire::TOGETHER,
        Dialect::Venice => &openai::wire::VENICE,
        Dialect::Xai => &riglite::providers::xai::DIALECT,
        Dialect::Xiaomimimo => &openai::wire::XIAOMIMIMO,
        Dialect::Zai => &openai::wire::ZAI,
    }
}

/// An OpenAI-shaped client for `dialect` with `key`, on the shared reqwest
/// transport, honoring the endpoint override.
pub(super) fn openai_client(
    dialect: &openai::wire::Dialect,
    key: &str,
    base_url: Option<&str>,
) -> openai::OpenAI {
    openai_client_with_route(dialect, key, base_url, None)
}

/// Like [`openai_client`], forcing the completion route when one is given.
/// A generic OpenAI-compatible server (no vendor dialect) serves Chat
/// Completions, not OpenAI's Responses endpoint.
pub(super) fn openai_client_with_route(
    dialect: &openai::wire::Dialect,
    key: &str,
    base_url: Option<&str>,
    route: Option<openai::Route>,
) -> openai::OpenAI {
    let mut config = openai::OpenAIConfig::with_key(dialect, key);
    if let Some(url) = base_url {
        config = config.with_base_url(url);
    }
    if let Some(route) = route {
        config = config.with_route(route);
    }
    config.client()
}

/// GitHub token formats (`gho_`, `ghp_`, `ghu_`, `ghs_`, `ghr_`, fine-grained
/// `github_pat_`). A pasted Copilot credential that looks like one is a GitHub
/// token to exchange for a Copilot API key, not a Copilot API key itself.
pub(super) fn is_github_token(token: &str) -> bool {
    ["gho_", "ghp_", "ghu_", "ghs_", "ghr_", "github_pat_"]
        .iter()
        .any(|prefix| token.starts_with(prefix))
}

/// The ChatGPT subscription backend has no model-listing endpoint; these
/// known models stand in (the caller enriches them with catalog metadata by
/// id).
pub(super) fn chatgpt_builtin_models() -> Vec<crate::Model> {
    // ChatGPT's Codex surface has no model-listing endpoint; these are the
    // models OpenAI recommends for subscription sign-in per the official
    // Codex models page.
    [
        ("gpt-6-astra", "GPT-6 Astra"),
        ("gpt-5.6-sol", "GPT-5.6 Sol"),
        ("gpt-5.6-terra", "GPT-5.6 Terra"),
        ("gpt-5.6-luna", "GPT-5.6 Luna"),
    ]
    .into_iter()
    .map(|(id, name)| riglite::model::ModelInfo::new(id, name))
    .collect()
}

impl ProviderClient {
    pub fn build(
        kind: ProviderKind,
        api_key: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<Self> {
        Self::build_with_device_code(kind, api_key, base_url, None)
    }

    /// Like [`ProviderClient::build`], with an optional device-code callback
    /// for the OAuth-backed providers (`chatgpt`, `copilot`). With a callback,
    /// signing in without an API key runs the interactive device flow and
    /// surfaces the prompt; without one, a missing token fails fast with an
    /// actionable sign-in error instead of blocking on an unattended flow.
    pub fn build_with_device_code(
        kind: ProviderKind,
        api_key: Option<&str>,
        base_url: Option<&str>,
        on_device_code: Option<DeviceCodeHandler>,
    ) -> Result<Self> {
        let base_url = base_url
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string);

        // Build the OpenAi arm for one of the OpenAI-shaped vendor dialects:
        // the key is required, the endpoint override optional, and the
        // dialect supplies provider-specific defaults and request quirks.
        macro_rules! openai_vendor_client {
            ($dialect:expr) => {{
                let key = api_key.ok_or(LlmError::Provider("API key required".into()))?;
                (
                    ListImpl::OpenAi(Box::new(openai_client(&$dialect, key, base_url.as_deref()))),
                    None,
                )
            }};
        }

        let (list, oauth) = match kind.r#type {
            ProviderType::Openai | ProviderType::Vercel => {
                openai_vendor_client!(openai::wire::OPENAI)
            }
            ProviderType::OpenaiCompat => {
                // The vendor dialect selects the wire (endpoints, quirks); a
                // missing dialect is the generic OpenAI-compatible surface,
                // which serves Chat Completions rather than the OpenAI
                // dialect's Responses endpoint.
                let key = api_key.ok_or(LlmError::Provider("API key required".into()))?;
                let route = kind.dialect.is_none().then_some(openai::Route::Chat);
                let dialect = kind
                    .dialect
                    .map(wire_dialect)
                    .unwrap_or(&openai::wire::OPENAI);
                (
                    ListImpl::OpenAi(Box::new(openai_client_with_route(
                        dialect,
                        key,
                        base_url.as_deref(),
                        route,
                    ))),
                    None,
                )
            }
            ProviderType::Openrouter => openai_vendor_client!(openai::wire::OPENROUTER),
            ProviderType::Anthropic => {
                let key = api_key.ok_or(LlmError::Provider("API key required".into()))?;
                let mut config = anthropic::AnthropicConfig::new(key);
                if let Some(url) = base_url.as_deref() {
                    config = config.with_base_url(url);
                }
                (ListImpl::Anthropic(config.client()), None)
            }
            ProviderType::Google => {
                let key = api_key.ok_or(LlmError::Provider("API key required".into()))?;
                let mut config = gemini::GeminiConfig::new(key);
                if let Some(url) = base_url.as_deref() {
                    config = config.with_base_url(url);
                }
                (ListImpl::Gemini(config.client()), None)
            }
            ProviderType::Ollama => {
                let mut config = ollama::OllamaConfig::new().with_api_key(api_key.unwrap_or(""));
                if let Some(url) = base_url.as_deref() {
                    config = config.with_base_url(url);
                }
                (ListImpl::Ollama(config.client()), None)
            }
            ProviderType::Bedrock | ProviderType::GoogleVertex => {
                // These providers have no rig client (rig does not ship
                // bedrock or vertexai transports); fall back to an
                // OpenAI-compatible client at the configured URL.
                openai_vendor_client!(openai::wire::OPENAI)
            }
            ProviderType::Chatgpt => {
                let token = api_key.map(str::trim).filter(|k| !k.is_empty());
                // rig merges a generic assistant preamble into every request;
                // shuvarie always supplies its own preamble, so drop it and
                // tag the backend's telemetry with this app.
                let mut config =
                    openai::OpenAIConfig::with_key(&chatgpt::DIALECT, token.unwrap_or(""));
                config = config.with_instructions("");
                if let Some(identity) = config.identity.as_mut() {
                    identity.originator = "shuvarie".to_owned();
                }
                if let Some(url) = base_url.as_deref() {
                    config = config.with_base_url(url);
                }
                match token {
                    Some(_) => (ListImpl::OpenAi(Box::new(config.client())), None),
                    None => {
                        let gate = OAuthGate::new(Pending::ChatGpt {
                            config: Box::new(config),
                            authenticator: chatgpt_authenticator(on_device_code.as_ref()),
                        });
                        (ListImpl::Pending, Some(gate))
                    }
                }
            }
            ProviderType::Copilot => {
                let token = api_key.map(str::trim).filter(|k| !k.is_empty());
                match token {
                    // A pasted GitHub token exchanges for a Copilot session at
                    // first use; a plain Copilot key is the session itself.
                    Some(token) if !is_github_token(token) => {
                        let mut config = openai::OpenAIConfig::with_key(&copilot::DIALECT, token);
                        if let Some(url) = base_url.as_deref() {
                            config = config.with_base_url(url);
                        }
                        (ListImpl::Copilot(Box::new(config.client())), None)
                    }
                    Some(token) => {
                        let authenticator = copilot_authenticator(
                            copilot::auth::AuthSource::GitHubAccessToken(token.to_owned()),
                            on_device_code.as_ref(),
                        );
                        (
                            ListImpl::Pending,
                            Some(OAuthGate::new(Pending::Copilot {
                                base_url: base_url.clone(),
                                authenticator,
                            })),
                        )
                    }
                    None => {
                        let authenticator = copilot_authenticator(
                            copilot::auth::AuthSource::OAuth,
                            on_device_code.as_ref(),
                        );
                        (
                            ListImpl::Pending,
                            Some(OAuthGate::new(Pending::Copilot {
                                base_url: base_url.clone(),
                                authenticator,
                            })),
                        )
                    }
                }
            }
            ProviderType::Azure => {
                let key = api_key.ok_or(LlmError::Provider("API key required".into()))?;
                // rig's Azure dialect carries no default endpoint: the
                // resource endpoint (https://{name}.openai.azure.com) is
                // required on the connection.
                let endpoint = base_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .ok_or(LlmError::Provider("Azure endpoint required".into()))?;
                (
                    ListImpl::OpenAi(Box::new(
                        openai::OpenAIConfig::with_key(&openai::wire::AZURE, key)
                            .with_base_url(endpoint)
                            .client(),
                    )),
                    None,
                )
            }
            ProviderType::Llamafile => {
                // llama.cpp's `--api-key` is optional: an empty credential
                // sends no Authorization header at all.
                openai_vendor_client!(openai::wire::LLAMACPP)
            }
            ProviderType::Cohere => {
                let key = api_key.ok_or(LlmError::Provider("API key required".into()))?;
                let mut config = cohere::CohereConfig::new(key);
                if let Some(url) = base_url.as_deref() {
                    config = config.with_base_url(url);
                }
                (ListImpl::Cohere(config.client()), None)
            }
            ProviderType::Voyageai => {
                let key = api_key.ok_or(LlmError::Provider("API key required".into()))?;
                let mut config = voyageai::VoyageAiConfig::new(key);
                if let Some(url) = base_url.as_deref() {
                    config = config.with_base_url(url);
                }
                (ListImpl::Voyageai(config.client()), None)
            }
        };
        Ok(Self {
            kind,
            base_url,
            list,
            oauth,
        })
    }
}
