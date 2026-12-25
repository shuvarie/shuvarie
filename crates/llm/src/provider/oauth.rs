use super::*;

/// An OAuth-backed transport awaiting its first-use sign-in: the resolved
/// configuration plus the authenticator that builds the signed-in client.
#[derive(Debug, Clone)]
pub(super) enum Pending {
    ChatGpt {
        config: Box<openai::OpenAIConfig>,
        authenticator: chatgpt::auth::Authenticator,
    },
    Copilot {
        /// The caller's endpoint override, which wins over the API root the
        /// sign-in names.
        base_url: Option<String>,
        authenticator: copilot::auth::Authenticator,
    },
}

impl Pending {
    pub(super) async fn resolve(&self) -> Result<ListImpl> {
        match self {
            Pending::ChatGpt {
                config,
                authenticator,
            } => {
                // rig 0.46 has no `Client::authenticate`: the credential is
                // resolved through the transport and configured onto the
                // client (the `SignedInModel` handler re-resolves per request
                // instead, but a resolved client — what `OAuthGate` caches —
                // is what every operation here dispatches onto).
                let context = authenticator
                    .auth_context(&shared_http())
                    .await
                    .map_err(|error| LlmError::Provider(error.to_string()))?;
                let mut config = (**config).clone();
                config.api_key = context.api_key;
                if let Some(account_id) = context.account_id {
                    config = config.with_account_id(account_id);
                }
                Ok(ListImpl::OpenAi(Box::new(config.client())))
            }
            Pending::Copilot {
                base_url,
                authenticator,
            } => {
                let context = authenticator
                    .auth_context(&shared_http())
                    .await
                    .map_err(|error| LlmError::Provider(error.to_string()))?;
                // The Copilot dialect derives its endpoint from the session
                // token (`proxy-ep=`); the sign-in's own API root and then
                // the caller's override take precedence over that default.
                let mut config = openai::OpenAIConfig::with_key(&copilot::DIALECT, context.api_key);
                if let Some(api_base) = context.api_base {
                    config = config.with_base_url(api_base);
                }
                if let Some(url) = base_url.as_deref() {
                    config = config.with_base_url(url);
                }
                Ok(ListImpl::Copilot(Box::new(config.client())))
            }
        }
    }
}

/// One-time OAuth sign-in gate. Resolution reuses a cached credential when
/// present and valid, refreshes an expired one, and otherwise runs the
/// interactive device flow — firing the device-code callback supplied at
/// build time, which surfaces the verification URL + user code to the user.
/// A resolved transport is shared by every concurrent caller (clones share
/// the gate), so concurrent sign-ins serialize into one flow.
#[derive(Debug, Clone)]
pub(super) struct OAuthGate {
    pub(super) pending: Pending,
    pub(super) resolved: tokio::sync::OnceCell<ListImpl>,
}

impl OAuthGate {
    pub(super) fn new(pending: Pending) -> Self {
        Self {
            pending,
            resolved: tokio::sync::OnceCell::new(),
        }
    }

    pub(super) async fn resolved(&self) -> Result<&ListImpl> {
        self.resolved
            .get_or_try_init(|| async { self.pending.resolve().await })
            .await
    }
}

/// The device-code callback wiring rig needs: shuvarie's handler wrapped in
/// rig's `DeviceCodeHandler`, and whether the interactive flow is allowed at
/// all (without a handler the sign-in fails fast with an actionable error
/// instead of blocking on an unattended flow).
pub(super) fn device_code(
    handler: Option<&DeviceCodeHandler>,
) -> (chatgpt::auth::DeviceCodeHandler, bool) {
    match handler {
        Some(handler) => {
            let handler = Arc::clone(handler);
            (
                chatgpt::auth::DeviceCodeHandler::new(move |prompt| {
                    handler(crate::auth::DeviceCodePrompt {
                        verification_uri: prompt.verification_uri,
                        user_code: prompt.user_code,
                    });
                }),
                true,
            )
        }
        None => (chatgpt::auth::DeviceCodeHandler::default(), false),
    }
}

pub(super) fn chatgpt_authenticator(
    handler: Option<&DeviceCodeHandler>,
) -> chatgpt::auth::Authenticator {
    let (device, allow_flow) = device_code(handler);
    // Credentials stay in this process's memory: the resolved client is
    // cached by `OAuthGate`, so nothing needs to survive a restart (rig 0.46
    // takes a `TokenStore` where it took an optional auth-file path).
    chatgpt::auth::Authenticator::new(
        chatgpt::auth::AuthSource::OAuth,
        chatgpt::auth::MemoryTokenStore::default(),
        device,
        allow_flow,
    )
}

pub(super) fn copilot_authenticator(
    source: copilot::auth::AuthSource,
    handler: Option<&DeviceCodeHandler>,
) -> copilot::auth::Authenticator {
    let (device, allow_flow) = device_code(handler);
    copilot::auth::Authenticator::new(
        source,
        copilot::auth::MemoryTokenStore::default(),
        device,
        allow_flow,
    )
}
