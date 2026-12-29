use super::*;

/// The configured per-result character cap in tokens, by the chars/4
/// heuristic both this crate and rig count with. `0` disables the cap, which
/// rig's budget spells as "no result is stubbed for size".
pub(super) fn tool_result_tokens(chars: usize) -> u64 {
    if chars == 0 {
        u64::MAX
    } else {
        (chars / 4) as u64
    }
}

/// Build a context budget for the active model from the catalog's known
/// context length (or the config's fallback) and the `[context]` settings.
/// Returns `None` when context management is disabled.
///
/// Both sizes follow the model's window: the reserve is the one the window
/// affords (a configured `reserved` replaces it), and the tail is a share of
/// the window up to a cap (a configured `keep-recent-tokens` is held to that
/// cap). A fixed twenty thousand tokens is most of a sixty-five-thousand-token
/// window and a rounding error on a six-hundred-thousand-token one.
pub(super) fn context_budget(
    config: &Config,
    provider: Option<&selune::Provider>,
    model: &str,
) -> Option<shuvarie_llm::ContextBudget> {
    if config.context.disabled {
        return None;
    }
    let known = catalog_window(provider, model);
    let window = known.unwrap_or(config.context.fallback_context_length);
    let reserved = match config.context.reserved {
        0 => shuvarie_llm::reserve(window, 0),
        reserved => reserved,
    };
    Some(
        shuvarie_llm::ContextBudget::new(window)
            // Only a catalog window is a fact. The fallback bounds the request
            // for trimming, but a guessed window must not drive the measured
            // compaction stop for a custom model.
            .with_trigger_window(known.unwrap_or(0))
            .reserved(reserved)
            .tail(shuvarie_llm::tail_budget(
                window,
                config.context.keep_recent_tokens,
            ))
            .per_result(tool_result_tokens(config.context.tool_output_max_chars))
            // Pruning is this crate's reclaiming layer, so a request trimmed below
            // the window never silently becomes a fragment of the conversation the
            // store holds: the run stops and the caller compacts instead.
            .allow_drop(false)
            .prune(config.context.prune_tool_results),
    )
}

/// The context budget the subagent tool runs under: the turn's own when the
/// spawns stream on the same model, else one sized for the subagent's model —
/// an `active` `subagent-model` override can name a model with a different
/// window than the turn's.
pub(super) fn subagent_budget(
    config: &Config,
    provider: Option<&selune::Provider>,
    turn_budget: Option<shuvarie_llm::ContextBudget>,
    turn_model: &str,
    subagent_model: &str,
) -> Option<shuvarie_llm::ContextBudget> {
    if subagent_model == turn_model {
        return turn_budget;
    }
    context_budget(config, provider, subagent_model).map(|b| {
        b.preamble(shuvarie_llm::estimate_text_tokens(
            crate::agents::SUBAGENT_PREAMBLE,
        ))
    })
}

/// The catalog's context window for `model`, when the catalog lists it with a
/// usable (positive) window.
pub(super) fn catalog_window(provider: Option<&selune::Provider>, model: &str) -> Option<u64> {
    provider
        .and_then(|p| crate::catalog::context_length(p, model))
        .map(|n| n.max(0) as u64)
        .filter(|&n| n > 0)
}

/// The `[context]` limits one compaction runs under for `model`, and where it
/// keeps what it replaces.
///
/// The spill directory comes from the config so a test that compacts does not
/// write into a real user's data directory; unset means the platform data
/// directory.
pub(super) fn compaction_settings(
    config: &Config,
    provider: Option<&selune::Provider>,
    model: &str,
) -> crate::compaction::CompactionSettings {
    // Compaction is sized from the model's window only when the catalog knows
    // it; an unknown model keeps `0` so the unknown-window defaults apply
    // instead of a guess that could keep too much or too little.
    let window = catalog_window(provider, model).unwrap_or(0);
    let limits = crate::compaction::CompactionLimits {
        keep_recent_tokens: shuvarie_llm::tail_budget(window, config.context.keep_recent_tokens),
        window,
    };
    match &config.context.transcript_dir {
        Some(dir) => crate::compaction::CompactionSettings::data_dir(limits)
            .with_transcripts(Some(std::path::PathBuf::from(dir))),
        None => crate::compaction::CompactionSettings::data_dir(limits),
    }
}

/// The catalog provider an active connection resolves to: the connection is
/// keyed by its own id, so the lookup goes through its `catalog` field rather
/// than the connection key.
pub(super) fn active_catalog_provider<'a>(
    connections: &Connections,
    providers: &'a [selune::Provider],
) -> Option<&'a selune::Provider> {
    let active = connections.active.as_ref()?;
    let id = connections.providers.get(&active.provider)?.catalog_id()?;
    crate::catalog::find_provider(providers, id)
}

/// [`compaction_settings`] for the active connection, resolved through the catalog.
pub(super) fn active_compaction_settings(ctx: &CoreCtx) -> crate::compaction::CompactionSettings {
    let providers = crate::catalog::providers();
    let provider = active_catalog_provider(&ctx.connections, &providers);
    let model = ctx
        .connections
        .active
        .as_ref()
        .and_then(|active| active.model.as_deref())
        .unwrap_or_default();
    compaction_settings(&ctx.config, provider, model)
}
