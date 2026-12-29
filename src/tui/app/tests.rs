use super::*;
use crate::tui::utils::hint_label;
use std::path::Path;
use termina::event::{KeyCode, Modifiers};

fn app_with(connections: Connections) -> App {
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    App::new(
        UiPrefs::default(),
        KeysConfig::default(),
        CodemodePrefs::default(),
        AssistedByConfig::default(),
        shuvarie_core::ResolvedTheme::faerun(),
        ThemeSet::default(),
        ThemeVariant::Dark,
        RegistriesConfig::default(),
        connections,
        tx,
        120,
        WorkspaceInfo::default(),
        PathBuf::new(),
        None,
    )
}

fn app_with_rx(
    connections: Connections,
) -> (App, tokio::sync::mpsc::Receiver<shuvarie_core::Command>) {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let app = App::new(
        UiPrefs::default(),
        KeysConfig::default(),
        CodemodePrefs::default(),
        AssistedByConfig::default(),
        shuvarie_core::ResolvedTheme::faerun(),
        ThemeSet::default(),
        ThemeVariant::Dark,
        RegistriesConfig::default(),
        connections,
        tx,
        120,
        WorkspaceInfo::default(),
        PathBuf::new(),
        None,
    );
    (app, rx)
}

/// An app whose `ui.theme` pref is `pref` (`None` = the unset default),
/// resolved for a dark terminal like `app_with`.
fn app_with_theme_pref(pref: Option<&str>) -> App {
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let ui = UiPrefs {
        theme: pref.map(str::to_string),
        ..UiPrefs::default()
    };
    let theme_set = ThemeSet::default();
    let detected = ThemeVariant::Dark;
    let theme = theme_set.resolve(ui.theme.as_deref(), detected);
    App::new(
        ui,
        KeysConfig::default(),
        CodemodePrefs::default(),
        AssistedByConfig::default(),
        theme,
        theme_set,
        detected,
        RegistriesConfig::default(),
        Connections::default(),
        tx,
        120,
        WorkspaceInfo::default(),
        PathBuf::new(),
        None,
    )
}

/// Drain every command the app has sent so far (the dialogs queue more than
/// one per edit: a hint request, then the re-ranking that follows it).
fn take_commands(
    rx: &mut tokio::sync::mpsc::Receiver<shuvarie_core::Command>,
) -> Vec<shuvarie_core::Command> {
    let mut out = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        out.push(cmd);
    }
    out
}

fn active_session(app: &mut App) {
    app.welcome.close();
    app.overlay = Overlay::None;
    app.session.session_id = Some(uuid::Uuid::now_v7());
}

fn connected() -> Connections {
    let mut connections = Connections::default();
    let provider = shuvarie_core::ProviderConfig::new("Anthropic", "anthropic", None, None);
    connections.providers.insert("anthropic".into(), provider);
    connections.active = Some(shuvarie_core::Active {
        provider: "anthropic".into(),
        model: Some("claude-sonnet-4-5".into()),
        variant: None,
        subagent_model: None,
    });
    connections
}

/// A connection's active-model context window, read from the live catalog
/// instead of a pinned literal, so a registry bump (a renamed model, a new
/// context window) does not fail the test.
fn catalog_context_window(catalog_id: &str, model: &str) -> u64 {
    let providers = shuvarie_core::catalog::providers();
    shuvarie_core::catalog::find_provider(&providers, catalog_id)
        .and_then(|provider| shuvarie_core::catalog::context_length(provider, model))
        .unwrap_or_else(|| panic!("no catalog `{catalog_id}` model `{model}`"))
        .max(0) as u64
}

/// The reasoning-effort variants the catalog declares for a model, in
/// declared order — the expectation side of the same lookup the app makes.
fn catalog_model_variants(catalog_id: &str, model: &str) -> Vec<String> {
    let providers = shuvarie_core::catalog::providers();
    let provider = shuvarie_core::catalog::find_provider(&providers, catalog_id)
        .unwrap_or_else(|| panic!("no catalog provider `{catalog_id}`"));
    shuvarie_core::catalog::find_model(provider, model)
        .map(shuvarie_core::catalog::model_variants)
        .unwrap_or_else(|| panic!("no catalog model `{model}` in `{catalog_id}`"))
        .to_vec()
}

/// A catalog model's display name, read from the live catalog instead of a
/// pinned literal, so a registry bump does not fail the test.
fn catalog_model_name(catalog_id: &str, model: &str) -> String {
    let providers = shuvarie_core::catalog::providers();
    let provider = shuvarie_core::catalog::find_provider(&providers, catalog_id)
        .unwrap_or_else(|| panic!("no catalog provider `{catalog_id}`"));
    shuvarie_core::catalog::model_display_name(provider, model)
        .unwrap_or_else(|| panic!("no display name for catalog model `{model}`"))
        .to_string()
}

/// The first model the catalog declares for `catalog_id` with no
/// reasoning-effort variants, so the no-variant cases exercise real catalog
/// data instead of pinning a model that may gain variants later.
fn catalog_model_without_variants(catalog_id: &str) -> String {
    let providers = shuvarie_core::catalog::providers();
    let provider = shuvarie_core::catalog::find_provider(&providers, catalog_id)
        .unwrap_or_else(|| panic!("no catalog provider `{catalog_id}`"));
    provider
        .models
        .iter()
        .find(|model| shuvarie_core::catalog::model_variants(model).is_empty())
        .unwrap_or_else(|| panic!("catalog `{catalog_id}` has no variant-free model"))
        .id
        .clone()
}

#[test]
fn catalog_context_length_maps_catalog_and_alias_model_id() {
    // The registry renames models between bumps, so the alias this test
    // exercises is the connection's own: a bare `claude-opus-4-5` still has
    // to resolve to its dated catalog snapshot.
    let mut connections = connected();
    connections.active.as_mut().unwrap().model = Some("claude-opus-4-5".into());
    let app = app_with(connections);
    assert_eq!(
        catalog_context_length(&app.ctx.connections),
        Some(catalog_context_window("anthropic", "claude-opus-4-5")),
        "connection model alias `claude-opus-4-5` must map to the dated catalog entry"
    );
}

fn oauth_connected() -> Connections {
    let mut connections = Connections::default();
    let provider = shuvarie_core::ProviderConfig::new("ChatGPT", "chatgpt", None, None);
    connections.providers.insert("chatgpt".into(), provider);
    connections.active = Some(shuvarie_core::Active {
        provider: "chatgpt".into(),
        model: None,
        variant: None,
        subagent_model: None,
    });
    connections
}

#[test]
fn auth_prompt_opens_popup_and_outcome_closes_it_with_notice() {
    let mut app = app_with(oauth_connected());
    app.update(AppMessage::Auth(AuthMessage::Prompt {
        provider: "ChatGPT".into(),
        verification_uri: "https://auth.openai.com/codex/device".into(),
        user_code: "ABCD-1234".into(),
    }));
    assert!(app.auth.open, "prompt opens the popup");

    // Success closes the matching popup and surfaces a notice.
    app.update(AppMessage::Auth(AuthMessage::Succeeded {
        provider: "ChatGPT".into(),
    }));
    assert!(!app.auth.open, "success closes the popup");
    assert!(app.warning.open, "success surfaces a notice");
}

#[test]
fn auth_failure_for_another_provider_leaves_the_popup_open() {
    let mut app = app_with(oauth_connected());
    app.update(AppMessage::Auth(AuthMessage::Prompt {
        provider: "ChatGPT".into(),
        verification_uri: "https://auth.openai.com/codex/device".into(),
        user_code: "ABCD-1234".into(),
    }));
    app.update(AppMessage::Auth(AuthMessage::Failed {
        provider: "GitHub Copilot".into(),
        error: "timed out".into(),
    }));
    assert!(app.auth.open, "an unrelated failure keeps the prompt up");

    app.update(AppMessage::Auth(AuthMessage::Failed {
        provider: "ChatGPT".into(),
        error: "timed out".into(),
    }));
    assert!(!app.auth.open);
    assert!(app.warning.open);
}

#[test]
fn auth_open_browser_returns_an_open_browser_effect() {
    let mut app = app_with(oauth_connected());
    let effects = app.update(AppMessage::Auth(AuthMessage::OpenBrowser {
        url: "https://auth.openai.com/codex/device".into(),
    }));
    let [AppEffect::OpenBrowser(url)] = effects.as_slice() else {
        panic!("expected an OpenBrowser effect, got {effects:?}");
    };
    assert_eq!(url, "https://auth.openai.com/codex/device");
}

#[tokio::test]
async fn submitting_a_keyless_oauth_provider_kicks_off_sign_in() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.open_add_provider();
    app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
    let form = app.add_provider_form.as_mut().unwrap();
    form.name.set("ChatGPT");
    form.kind.set("chatgpt");
    form.api_key.clear();
    app.update(AppMessage::AddProvider(AddProviderMessage::Submit));
    let mut saw_login = false;
    while let Ok(cmd) = rx.try_recv() {
        if matches!(cmd, shuvarie_core::Command::AuthProviderLogin { .. }) {
            saw_login = true;
        }
    }
    assert!(
        saw_login,
        "keyless chatgpt submit must send AuthProviderLogin"
    );
}

#[tokio::test]
async fn submitting_an_oauth_provider_always_kicks_off_sign_in() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.open_add_provider();
    app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
    let form = app.add_provider_form.as_mut().unwrap();
    form.name.set("ChatGPT");
    form.kind.set("chatgpt");
    form.api_key.set("tok");
    app.update(AppMessage::AddProvider(AddProviderMessage::Submit));
    let mut saw_login = false;
    while let Ok(cmd) = rx.try_recv() {
        if matches!(cmd, shuvarie_core::Command::AuthProviderLogin { .. }) {
            saw_login = true;
        }
    }
    assert!(
        saw_login,
        "OAuth2 device-flow kinds always kick off sign-in"
    );
}

#[tokio::test]
async fn the_sync_picker_sends_the_chosen_copy_and_returns_to_the_form() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.open_add_provider();
    assert!(app.overlay == Overlay::AddProvider);
    let sources = app
        .add_provider_form
        .as_ref()
        .expect("the form is open")
        .registries
        .sync_sources();
    assert_eq!(sources.len(), 2, "the built-in registry offers both copies");

    app.open_sync_from(sources);
    assert!(app.overlay == Overlay::SyncFrom);
    take_commands(&mut rx);

    // The built-in copy is the second row.
    app.update(AppMessage::SyncFrom(SyncFromMessage::Next));
    app.update(AppMessage::SyncFrom(SyncFromMessage::Select));
    assert!(
        app.overlay == Overlay::AddProvider,
        "the picker hands the page back to the selector that opened it"
    );
    let commands = take_commands(&mut rx);
    assert!(
        matches!(
            commands.as_slice(),
            [shuvarie_core::Command::SyncRegistry { registry, source }]
                if registry == shuvarie_core::catalog::SELUNE_REGISTRY
                    && *source == RegistrySource::Builtin
        ),
        "the pick syncs the built-in registry from its bundled catalog: {commands:?}"
    );
}

#[tokio::test]
async fn dismissing_the_sync_picker_sends_nothing() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.open_add_provider();
    let sources = app
        .add_provider_form
        .as_ref()
        .expect("the form is open")
        .registries
        .sync_sources();
    app.open_sync_from(sources);
    take_commands(&mut rx);

    app.update(AppMessage::SyncFrom(SyncFromMessage::Close));
    assert!(app.overlay == Overlay::AddProvider);
    assert!(take_commands(&mut rx).is_empty(), "nothing was synced");
}

#[tokio::test]
async fn the_model_picker_offers_every_configured_registry_to_sync_from() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.registries.custom.push(shuvarie_core::CustomRegistry {
        name: "acme".into(),
        url: Some("https://acme.test/providers.json".into()),
        ..shuvarie_core::CustomRegistry::default()
    });
    app.open_model_picker();
    take_commands(&mut rx);

    let sources = app.model_picker.registries.sync_sources();
    let labels: Vec<&str> = sources.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "Selune · online registry",
            "Selune · builtin registry",
            "acme"
        ]
    );

    app.open_sync_from(sources);
    assert!(app.overlay == Overlay::SyncFrom);
    // The custom registry is the last row.
    app.update(AppMessage::SyncFrom(SyncFromMessage::Next));
    app.update(AppMessage::SyncFrom(SyncFromMessage::Next));
    app.update(AppMessage::SyncFrom(SyncFromMessage::Select));
    assert!(app.overlay == Overlay::ModelPicker);
    let commands = take_commands(&mut rx);
    assert!(
        matches!(
            commands.as_slice(),
            [shuvarie_core::Command::SyncRegistry { registry, source }]
                if registry == "acme" && *source == RegistrySource::Online
        ),
        "the custom registry syncs from its url: {commands:?}"
    );
}

#[tokio::test]
async fn submitting_a_non_oauth_provider_sends_no_sign_in() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.open_add_provider();
    app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
    let form = app.add_provider_form.as_mut().unwrap();
    form.name.set("Acme");
    form.kind.set("openai");
    form.api_key.set("tok");
    app.update(AppMessage::AddProvider(AddProviderMessage::Submit));
    while let Ok(cmd) = rx.try_recv() {
        assert!(
            !matches!(cmd, shuvarie_core::Command::AuthProviderLogin { .. }),
            "key-based kinds must not trigger the device flow: {cmd:?}"
        );
    }
}

#[tokio::test]
async fn submitting_an_env_keyed_provider_saves_the_variable() {
    // SAFETY: the test owns this variable for its whole body.
    unsafe { std::env::set_var("SHUVARIE_TEST_APP_PROVIDER_KEY", "sk-env") };
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.open_add_provider();
    app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
    let form = app.add_provider_form.as_mut().unwrap();
    form.name.set("Acme");
    form.kind.set("openai");
    // A custom provider has no catalog entry naming the variable, so pick
    // the env source directly: the popup only offers it for a set variable,
    // and `Alt+E` therefore has nothing to toggle here.
    form.key_source = crate::tui::add_provider::KeySource::Env;
    form.api_key_env.set("SHUVARIE_TEST_APP_PROVIDER_KEY");
    app.update(AppMessage::AddProvider(AddProviderMessage::Submit));

    let mut saved = None;
    while let Ok(cmd) = rx.try_recv() {
        if let shuvarie_core::Command::AddProvider { config, .. } = cmd {
            saved = Some(config);
        }
    }
    // SAFETY: the test owns this variable for its whole body.
    unsafe { std::env::remove_var("SHUVARIE_TEST_APP_PROVIDER_KEY") };
    let config = saved.expect("the env-keyed provider must be saved");
    assert_eq!(config.api_key, None, "no secret reaches the file");
    assert_eq!(
        config.api_key_env.as_deref(),
        Some("SHUVARIE_TEST_APP_PROVIDER_KEY")
    );
}

#[test]
fn catalog_context_length_is_none_without_active_model() {
    let mut connections = connected();
    connections.active.as_mut().unwrap().model = None;
    assert_eq!(catalog_context_length(&connections), None);
}

fn detected(name: &str, env: &str) -> DetectedProvider {
    DetectedProvider {
        catalog_id: name.to_lowercase(),
        name: name.to_string(),
        env: env.to_string(),
        kind: "openai-compat".to_string(),
        base_url: None,
    }
}

#[tokio::test]
async fn confirming_a_provider_scan_registers_every_detection() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    active_session(&mut app);
    app.provider_scan.open(vec![
        detected("Acme", "ACME_API_KEY"),
        detected("Beta", "BETA_API_KEY"),
    ]);
    app.overlay = Overlay::ProviderScan;

    app.update(AppMessage::ProviderScan(ProviderScanMessage::Confirm));

    let commands = take_commands(&mut rx);
    let added: Vec<_> = commands
        .iter()
        .filter_map(|cmd| match cmd {
            shuvarie_core::Command::AddProvider { config, .. } => Some(config.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        added.len(),
        2,
        "one AddProvider per detection: {commands:?}"
    );
    assert_eq!(
        added[0].api_key_env.as_deref(),
        Some("ACME_API_KEY"),
        "the connection points at the variable instead of copying the key"
    );
    assert!(added[0].api_key.is_none());
    assert_eq!(added[0].catalog.as_deref(), Some("acme"));

    // Nothing was active, so the first detection takes over and its models
    // are asked for: the user is left ready to send.
    let active = app
        .ctx
        .connections
        .active
        .as_ref()
        .map(|active| active.provider.clone())
        .expect("a scan with nothing active picks one");
    assert!(
        commands.iter().any(|cmd| matches!(
            cmd,
            shuvarie_core::Command::SetActiveProvider { name } if name == &active
        )),
        "the first detection becomes active: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|cmd| matches!(cmd, shuvarie_core::Command::ListModels { .. })),
        "the active provider's models are listed: {commands:?}"
    );
    assert_eq!(app.ctx.connections.providers.len(), 2);
    assert!(!app.provider_scan.open, "confirming closes the dialog");
    assert!(matches!(app.overlay, Overlay::None));
}

#[tokio::test]
async fn a_provider_scan_keeps_the_active_provider() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.provider_scan
        .open(vec![detected("Acme", "ACME_API_KEY")]);
    app.overlay = Overlay::ProviderScan;

    app.update(AppMessage::ProviderScan(ProviderScanMessage::Confirm));

    let commands = take_commands(&mut rx);
    assert!(
        commands
            .iter()
            .all(|cmd| !matches!(cmd, shuvarie_core::Command::SetActiveProvider { .. })),
        "a configured machine keeps its provider: {commands:?}"
    );
    assert_eq!(
        app.ctx
            .connections
            .active
            .as_ref()
            .map(|a| a.provider.as_str()),
        Some("anthropic")
    );
}

#[tokio::test]
async fn cancelling_a_provider_scan_adds_nothing() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    active_session(&mut app);
    app.provider_scan
        .open(vec![detected("Acme", "ACME_API_KEY")]);
    app.overlay = Overlay::ProviderScan;

    app.update(AppMessage::ProviderScan(ProviderScanMessage::Cancel));

    assert!(take_commands(&mut rx).is_empty());
    assert!(app.ctx.connections.providers.is_empty());
    assert!(!app.provider_scan.open);
    assert!(matches!(app.overlay, Overlay::None));
}

/// The provider dialog's scan row hands back every detection as an offer
/// over the form, which stays up to be returned to.
#[tokio::test]
async fn the_provider_dialog_offers_a_scan_over_its_form() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    active_session(&mut app);
    app.open_add_provider();
    let _ = take_commands(&mut rx);

    app.open_provider_scan(vec![detected("Acme", "ACME_API_KEY")]);

    assert!(app.provider_scan.open);
    assert!(matches!(app.overlay, Overlay::ProviderScan));
    assert!(
        app.add_provider_form.is_some(),
        "the form stays up under the offer"
    );

    // Declining puts the list back rather than closing it.
    app.update(AppMessage::ProviderScan(ProviderScanMessage::Cancel));
    assert!(!app.provider_scan.open);
    assert!(matches!(app.overlay, Overlay::AddProvider));
    assert!(app.add_provider_form.is_some());
    assert!(app.ctx.connections.providers.is_empty());
}

/// An empty scan says so on the form that asked, instead of opening an
/// offer with nothing in it.
#[tokio::test]
async fn an_empty_scan_from_the_dialog_reports_on_the_form() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    active_session(&mut app);
    app.open_add_provider();
    let _ = take_commands(&mut rx);

    app.open_provider_scan(Vec::new());

    assert!(!app.provider_scan.open);
    assert!(matches!(app.overlay, Overlay::AddProvider));
    let error = app
        .add_provider_form
        .as_ref()
        .and_then(|form| form.error.clone())
        .expect("the form explains why there was nothing to add");
    assert!(error.contains("no unregistered provider"), "{error}");
}

/// Confirming a scan opened from the dialog registers the providers and
/// pages on to the model picker, exactly as submitting the form does: a
/// provider with no model cannot send.
#[tokio::test]
async fn confirming_a_scan_from_the_dialog_pages_on_to_the_model_picker() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    active_session(&mut app);
    app.open_add_provider();
    let _ = take_commands(&mut rx);
    app.open_provider_scan(vec![detected("Acme", "ACME_API_KEY")]);

    app.update(AppMessage::ProviderScan(ProviderScanMessage::Confirm));

    let active = app
        .ctx
        .connections
        .active
        .as_ref()
        .map(|active| active.provider.clone())
        .expect("the scan activates the provider it registered");
    assert_eq!(
        app.pending_model_pick.as_deref(),
        Some(active.as_str()),
        "its model list is what the picker waits for"
    );
    assert!(
        matches!(app.overlay, Overlay::AddProvider),
        "the page stays up while the models load"
    );

    // The models arriving pages on to the picker over that page.
    app.update(AppMessage::ModelsLoaded {
        provider_name: active,
        models: vec![named_live_model("acme-1", "Acme One")],
    });
    assert!(app.model_picker.open);
    assert!(matches!(app.overlay, Overlay::ModelPicker));
}

#[test]
fn catalog_model_display_name_maps_the_catalog_model_id() {
    // The registry renames models between bumps, so the alias this test
    // exercises is the connection's own: a bare `claude-opus-4-5` still has
    // to resolve to its dated catalog snapshot.
    let mut connections = connected();
    connections.active.as_mut().unwrap().model = Some("claude-opus-4-5".into());
    assert_eq!(
        catalog_model_display_name(&connections, "anthropic", "claude-opus-4-5"),
        Some(catalog_model_name("anthropic", "claude-opus-4-5")),
        "the model's display name must come from the catalog"
    );
}

#[test]
fn catalog_model_display_name_is_none_for_an_unknown_model() {
    let connections = connected();
    assert_eq!(
        catalog_model_display_name(&connections, "anthropic", "not-a-real-model"),
        None,
        "an unknown model has no catalog display name"
    );
}

#[test]
fn active_model_display_falls_back_to_the_model_id() {
    let mut connections = connected();
    connections.active.as_mut().unwrap().model = Some("not-a-real-model".into());
    let app = app_with(connections);
    assert_eq!(
        app.active_model_display(),
        Some("not-a-real-model".into()),
        "an uncatalogued model keeps its id as the label"
    );
}

#[test]
fn active_model_display_prefers_the_catalog_name_over_the_live_listing() {
    let mut connections = connected();
    connections.active.as_mut().unwrap().model = Some("claude-opus-4-5".into());
    let mut app = app_with(connections);
    app.models.insert(
        "anthropic".into(),
        vec![named_live_model("claude-opus-4-5", "Live Claude Opus 4.5")],
    );
    assert_eq!(
        app.active_model_display(),
        Some(catalog_model_name("anthropic", "claude-opus-4-5")),
        "the catalog's name wins over the live listing's"
    );
}

#[test]
fn active_model_display_uses_the_live_listing_name_when_the_catalog_has_none() {
    let mut connections = connected();
    connections.active.as_mut().unwrap().model = Some("acme-mini".into());
    let mut app = app_with(connections);
    app.models.insert(
        "anthropic".into(),
        vec![named_live_model("acme-mini", "Acme Mini")],
    );
    assert_eq!(
        app.active_model_display(),
        Some("Acme Mini".into()),
        "a model outside the catalog keeps its live listing's name"
    );
}

#[test]
fn catalog_context_length_uses_connection_catalog_field() {
    let mut connections = connected();
    // An exact catalog id, so this covers the direct-hit path the `catalog`
    // field resolves through.
    connections.active.as_mut().unwrap().model = Some("claude-sonnet-4-6".into());
    let pc = connections.providers.get_mut("anthropic").unwrap();
    *pc = pc.clone().with_catalog(Some("anthropic"));
    assert_eq!(
        catalog_context_length(&connections),
        Some(catalog_context_window("anthropic", "claude-sonnet-4-6")),
        "explicit `catalog` field must drive the Selune lookup"
    );
}

#[test]
fn catalog_context_length_resolves_tagged_ollama_cloud_variant() {
    let mut connections = Connections::default();
    let provider = shuvarie_core::ProviderConfig::new("Ollama Cloud", "ollama", None, None)
        .with_catalog(Some("ollama-cloud"));
    connections
        .providers
        .insert("ollama-cloud".into(), provider);
    connections.active = Some(shuvarie_core::Active {
        provider: "ollama-cloud".into(),
        model: Some("glm-5.3-flash".into()),
        variant: None,
        subagent_model: None,
    });
    assert_eq!(
        catalog_context_length(&connections),
        Some(catalog_context_window("ollama-cloud", "glm-5.3-flash")),
        "untagged connection model `glm-5.3-flash` must map to the tagged catalog entry"
    );
}

/// A connection on `catalog_id`, pinned to that provider's default large
/// model so a registry bump renaming models does not fail the test.
/// A connection on `provider`'s `model`, read from the embedded catalog
/// rather than a pinned id, so a registry revision cannot stale the
/// fixture.
fn connection_on(provider: &selune::Provider, model: &str) -> Connections {
    let id = provider.id.0.clone();
    let config = shuvarie_core::ProviderConfig::new(id.clone(), id.clone(), None, None)
        .with_catalog(Some(provider.id.0.as_str()));
    let mut connections = Connections::default();
    connections.providers.insert(id.clone(), config);
    connections.active = Some(shuvarie_core::Active {
        provider: id,
        model: Some(model.to_string()),
        variant: None,
        subagent_model: None,
    });
    connections
}

/// A catalog model that bills peak hours — provider-wide or its own — with
/// its provider.
fn scheduled_model() -> (selune::Provider, String) {
    let providers = shuvarie_core::catalog::providers();
    providers
        .iter()
        .find_map(|provider| {
            provider
                .models
                .iter()
                .find(|m| provider.peaks_for(m).is_some_and(|p| !p.periods.is_empty()))
                .map(|m| (provider.clone(), m.id.clone()))
        })
        .expect("the embedded catalog declares a peak schedule")
}

/// A catalog model with no peak schedule at all, exact id first so the
/// lookup cannot land on a differently scheduled alias.
fn unscheduled_model() -> (selune::Provider, String) {
    let providers = shuvarie_core::catalog::providers();
    providers
        .iter()
        .find_map(|provider| {
            provider
                .models
                .iter()
                .find(|m| provider.peaks_for(m).is_none_or(|p| p.periods.is_empty()))
                .map(|m| (provider.clone(), m.id.clone()))
        })
        .expect("the embedded catalog declares a model without a peak schedule")
}

#[test]
fn catalog_peaks_resolves_the_active_models_schedule() {
    let (provider, model) = scheduled_model();
    let expected = provider
        .peaks_for(provider.model(&model).expect("the model"))
        .expect("a schedule")
        .timezone;
    let connections = connection_on(&provider, &model);
    let schedule = catalog_peaks(&connections).expect("a scheduled catalog model");
    assert_eq!(schedule.timezone(), expected);
}

#[test]
fn catalog_peaks_is_none_without_a_schedule() {
    let (provider, model) = unscheduled_model();
    let connections = connection_on(&provider, &model);
    assert!(
        catalog_peaks(&connections).is_none(),
        "{} {model} declares no peak windows",
        provider.id.0
    );
    assert!(
        catalog_peaks(&connected()).is_none(),
        "a connection outside the catalog has no schedule"
    );
}

#[test]
fn peak_wake_is_armed_only_while_a_schedule_is_installed() {
    let (scheduled, model) = scheduled_model();
    let app = app_with(connection_on(&scheduled, &model));
    assert_eq!(app.peak_wake(), Some(PEAK_REFRESH));

    let (unscheduled, model) = unscheduled_model();
    assert!(
        app_with(connection_on(&unscheduled, &model))
            .peak_wake()
            .is_none(),
        "no schedule, no countdown to refresh"
    );
}

/// The one effect a finished turn produced, or a panic naming what came back
/// instead.
fn sole_notice(effects: Vec<AppEffect>) -> (Option<String>, Vec<PathBuf>) {
    assert_eq!(effects.len(), 1, "expected one effect, got {effects:?}");
    match effects.into_iter().next() {
        Some(AppEffect::Notify { body, sounds }) => (body, sounds),
        other => panic!("expected a Notify effect, got {other:?}"),
    }
}

/// Finishes the active turn and returns the effects it produced (the notice).
fn done(app: &mut App) -> Vec<AppEffect> {
    let effects = app.update(AppMessage::Session(SessionMessage::Chat(
        ChatMessage::StreamDone,
    )));
    assert!(
        effects
            .iter()
            .all(|effect| matches!(effect, AppEffect::Notify { .. })),
        "a finished turn only notifies: {effects:?}"
    );
    effects
}

#[test]
fn a_finished_turn_queues_a_desktop_notification() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.session.session_title = Some("Fix the login bug".into());
    let effects = done(&mut app);
    let (body, sounds) = sole_notice(effects);
    assert_eq!(
        body.as_deref(),
        Some("Shuvarie — agent completed: Fix the login bug")
    );
    assert_eq!(
        sounds,
        notify::candidates(None, DEFAULT_NOTIFY_SOUNDS),
        "with no sound named, the sound is on by default and the platform's own list plays"
    );
}

#[test]
fn a_finished_turn_without_a_session_title_names_the_app() {
    let mut app = app_with(connected());
    app.session.session_title = Some("\n".into());
    let effects = done(&mut app);
    assert_eq!(sole_notice(effects).0.as_deref(), Some("Shuvarie"));
}

#[test]
fn a_failed_turn_notifies_with_the_error_and_its_sound() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.notify.error_sound_file = Some(PathBuf::from("~/.local/share/sounds/error.oga"));
    let effects = app.update(AppMessage::Session(SessionMessage::Chat(
        ChatMessage::StreamError {
            error: "provider returned 500\nretry later".into(),
        },
    )));
    let (body, sounds) = sole_notice(effects);
    assert_eq!(
        body.as_deref(),
        Some("Shuvarie — agent error: provider returned 500"),
        "the toast carries the first line of the failure"
    );
    assert_eq!(
        sounds,
        [PathBuf::from("~/.local/share/sounds/error.oga")],
        "a named error sound is played alone, unexpanded (the player expands it)"
    );
}

/// With no error sound of its own named, a failure plays the platform's
/// preference order — on Linux, KDE's Ocean theme before the FreeDesktop
/// one — and the player picks the first of them the host has.
#[test]
fn a_failed_turn_with_no_named_sound_plays_the_platform_list() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let effects = app.update(AppMessage::Session(SessionMessage::Chat(
        ChatMessage::StreamError {
            error: "connection reset".into(),
        },
    )));
    assert_eq!(
        sole_notice(effects).1,
        notify::candidates(None, DEFAULT_NOTIFY_ERROR_SOUNDS),
        "the whole list travels, in order"
    );
}

#[test]
fn turning_the_toast_off_leaves_a_sound_only_notification() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.notify.toast = false;
    let effects = done(&mut app);
    let (body, sounds) = sole_notice(effects);
    assert!(body.is_none(), "`disabled #true` drops the toast");
    assert_eq!(
        sounds,
        notify::candidates(None, DEFAULT_NOTIFY_SOUNDS),
        "with no sound named, the platform's own list is played"
    );
}

#[test]
fn turning_the_sound_off_leaves_a_toast_only_notification() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.notify.sound = false;
    let effects = done(&mut app);
    let (body, sounds) = sole_notice(effects);
    assert!(body.is_some(), "`sound #false` keeps the toast");
    assert!(sounds.is_empty(), "`sound #false` silences the audio");
}

#[test]
fn notifications_off_queue_nothing() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.notify.toast = false;
    app.notify.sound = false;
    assert!(done(&mut app).is_empty());
}

#[test]
fn a_scheduled_retry_does_not_notify() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let effects = app.update(AppMessage::Session(SessionMessage::RetryScheduled {
        reason: "connection reset".into(),
        message: "connection reset by peer".into(),
        attempt: 1,
        max_attempts: 3,
        delay_ms: 500,
    }));
    assert!(effects.is_empty());
}

#[test]
fn a_cancelled_stream_does_not_notify() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let effects = app.update(AppMessage::Session(SessionMessage::Chat(
        ChatMessage::StreamCancelled,
    )));
    assert!(effects.is_empty());
}

/// A prompt to pick from, `header` short and `question` long.
fn question(header: &str, question: &str) -> shuvarie_core::QuestionPrompt {
    shuvarie_core::QuestionPrompt {
        question: question.into(),
        header: header.into(),
        options: vec![shuvarie_core::question::QuestionOption {
            label: "a".into(),
            description: String::new(),
        }],
        multiple: false,
        custom: false,
    }
}

/// The turn parks on the user at a permission ask: away from the terminal
/// that is invisible, so it notifies like a finished turn does (and plays
/// the sound the completion note plays).
#[test]
fn a_permission_prompt_notifies_with_the_request() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let effects = app.update(AppMessage::Session(SessionMessage::PermissionRequested {
        id: 3,
        description: "Run `cargo test`\n(the suite takes a minute)".into(),
        allow_session: true,
        allow_dir: false,
    }));
    let (body, sounds) = sole_notice(effects);
    assert_eq!(
        body.as_deref(),
        Some("Shuvarie — waiting for permission: Run `cargo test`"),
        "the toast carries the first line of the ask"
    );
    assert_eq!(
        sounds,
        notify::candidates(None, DEFAULT_NOTIFY_SOUNDS),
        "a prompt sounds like a completed turn"
    );
}

/// A question prompt blocks the turn the same way, so it notifies too —
/// with the header, the short label the model wrote for the toast-sized
/// form of the question.
#[test]
fn a_question_prompt_notifies_with_its_header() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let effects = app.update(AppMessage::Session(SessionMessage::QuestionAsked {
        id: 4,
        questions: vec![question("Pick", "Which database?\nTwo are supported.")],
    }));
    assert_eq!(
        sole_notice(effects).0.as_deref(),
        Some("Shuvarie — waiting for an answer: Pick")
    );
}

/// Without a header the question itself is the only text there is.
#[test]
fn a_question_without_a_header_notifies_with_the_question() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let effects = app.update(AppMessage::Session(SessionMessage::QuestionAsked {
        id: 5,
        questions: vec![question("  ", "Which database?\nTwo are supported.")],
    }));
    assert_eq!(
        sole_notice(effects).0.as_deref(),
        Some("Shuvarie — waiting for an answer: Which database?"),
        "a blank header falls back to the question, first line only"
    );
}

/// A prompt with no questions still names what the turn waits on.
#[test]
fn a_question_prompt_without_questions_still_notifies() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let effects = app.update(AppMessage::Session(SessionMessage::QuestionAsked {
        id: 6,
        questions: Vec::new(),
    }));
    assert_eq!(
        sole_notice(effects).0.as_deref(),
        Some("Shuvarie — waiting for an answer")
    );
}

/// A GPG loopback passphrase prompt parks the shell command until the user
/// answers, so it notifies like the other blocking prompts — naming the
/// command that asked.
#[test]
fn a_gpg_passphrase_prompt_notifies_with_the_command() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let effects = app.update(AppMessage::Session(SessionMessage::PassphraseRequested {
        id: 8,
        prompt: "Enter passphrase:".into(),
        command: "git commit -m \"sign the release\"".into(),
        attempt: 1,
        max_attempts: 3,
    }));
    let (body, sounds) = sole_notice(effects);
    assert_eq!(
        body.as_deref(),
        Some("Shuvarie — waiting for a GPG passphrase: git commit -m \"sign the release\"")
    );
    assert_eq!(sounds, notify::candidates(None, DEFAULT_NOTIFY_SOUNDS));
}

#[test]
fn turning_both_notifications_off_silences_a_waiting_prompt() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.notify.toast = false;
    app.notify.sound = false;
    let effects = app.update(AppMessage::Session(SessionMessage::PermissionRequested {
        id: 7,
        description: "Run `cargo test`".into(),
        allow_session: false,
        allow_dir: false,
    }));
    assert!(effects.is_empty());
}

#[test]
fn window_title_falls_back_to_new_session_title() {
    let app = app_with(connected());
    assert_eq!(app.window_title(), "Shuvarie — New Session");
}

#[test]
fn window_title_falls_back_to_new_session_title_without_connections() {
    let app = app_with(Connections::default());
    assert_eq!(app.window_title(), "Shuvarie — New Session");
}

#[test]
fn window_title_prefers_session_title() {
    let mut app = app_with(connected());
    app.session.session_title = Some("Fix the login bug".into());
    assert_eq!(app.window_title(), "Shuvarie — Fix the login bug");
}

#[test]
fn window_title_uses_first_line_of_session_title() {
    let mut app = app_with(Connections::default());
    app.session.session_title = Some("multi\nline".into());
    assert_eq!(app.window_title(), "Shuvarie — multi");
}

#[test]
fn window_title_falls_back_when_session_title_is_blank() {
    let mut app = app_with(connected());
    app.session.session_title = Some("\n".into());
    assert_eq!(app.window_title(), "Shuvarie — New Session");
}

#[test]
fn ctrl_c_clears_the_draft_then_quits_even_while_streaming() {
    let mut app = app_with(connected());
    app.welcome.close();
    app.overlay = Overlay::None;
    app.session.update(SessionMessage::TurnStarted {
        content: "hi".into(),
        attachments: Vec::new(),
        steered: false,
    });
    app.session
        .update(SessionMessage::Chat(ChatMessage::TokenReceived {
            content: "answer".into(),
        }));
    app.session.input.buffer.set("draft");
    let key = termina::event::KeyEvent::new(KeyCode::Char('c'), termina::event::Modifiers::CONTROL);
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(key))),
        Some(AppMessage::Session(SessionMessage::Text(
            TextAreaMessage::Clear
        )))
    ));
    app.update(AppMessage::Session(SessionMessage::Text(
        TextAreaMessage::Clear,
    )));
    assert!(app.session.input.is_empty(), "draft is cleared");
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(key))),
        Some(AppMessage::RequestQuit)
    ));
    app.update(AppMessage::RequestQuit);
    assert!(app.confirm_quit.open, "quit prompt opens");
    assert!(matches!(app.overlay, Overlay::ConfirmQuit));
}

#[test]
fn welcome_ctrl_c_opens_the_quit_prompt_and_confirming_quits() {
    let mut app = app_with(Connections::default());
    assert!(app.welcome.open, "welcome starts open without providers");
    let key = termina::event::KeyEvent::new(KeyCode::Char('c'), termina::event::Modifiers::CONTROL);
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(key))),
        Some(AppMessage::Welcome(WelcomeMessage::RequestQuit))
    ));
    app.update(AppMessage::Welcome(WelcomeMessage::RequestQuit));
    assert!(app.confirm_quit.open, "quit prompt opens over welcome");
    assert!(matches!(app.overlay, Overlay::ConfirmQuit));

    // The second Ctrl+C is routed by the confirm prompt itself.
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(key))),
        Some(AppMessage::ConfirmQuit)
    ));
    assert!(matches!(
        app.update(AppMessage::ConfirmQuit).as_slice(),
        [AppEffect::Quit]
    ));
}

#[test]
fn canceling_the_quit_prompt_restores_the_previous_screen() {
    let mut app = app_with(Connections::default());
    app.update(AppMessage::Welcome(WelcomeMessage::RequestQuit));
    assert!(matches!(app.overlay, Overlay::ConfirmQuit));

    app.update(AppMessage::CancelQuit);
    assert!(!app.confirm_quit.open, "cancel closes the prompt");
    assert!(app.welcome.open);
    assert!(matches!(app.overlay, Overlay::Welcome));

    // Outside the welcome screen, cancel still returns to the session.
    let mut app = app_with(connected());
    active_session(&mut app);
    app.update(AppMessage::RequestQuit);
    app.update(AppMessage::CancelQuit);
    assert!(matches!(app.overlay, Overlay::None));
}

#[test]
fn quit_on_an_idle_single_tab_exits_without_a_prompt() {
    let (mut app, _receivers) = app_with_tabs(1);
    let effect = app.run_command(CommandAction::Quit, None);
    assert!(matches!(effect.as_slice(), [AppEffect::Quit]));
    assert!(!app.confirm_quit.open, "a lone idle tab needs no prompt");
    assert!(matches!(app.overlay, Overlay::None));
}

#[test]
fn quit_confirms_while_an_agent_is_running() {
    let (mut app, mut receivers) = app_with_tabs(1);
    app.update(AppMessage::Session(SessionMessage::TurnStarted {
        content: "hi".into(),
        attachments: Vec::new(),
        steered: false,
    }));
    app.update(AppMessage::Session(SessionMessage::Chat(
        ChatMessage::TokenReceived {
            content: "answer".into(),
        },
    )));
    assert!(app.session.is_busy());

    assert!(
        app.run_command(CommandAction::Quit, None).is_none(),
        "the command waits for confirmation"
    );
    assert!(app.confirm_quit.open, "quit prompt opens");
    assert!(matches!(app.overlay, Overlay::ConfirmQuit));

    assert!(app.update(AppMessage::CancelQuit).is_empty());
    assert!(!app.confirm_quit.open);
    assert!(matches!(app.overlay, Overlay::None));
    assert!(app.session.is_busy(), "canceling leaves the turn running");
    assert!(
        take_commands(&mut receivers[0]).is_empty(),
        "nothing is cancelled before confirming"
    );

    assert!(app.run_command(CommandAction::Quit, None).is_none());
    let effect = app.update(AppMessage::ConfirmQuit);
    assert!(matches!(effect.as_slice(), [AppEffect::Quit]));
    assert!(!app.confirm_quit.open);
    let commands = take_commands(&mut receivers[0]);
    assert!(
        commands
            .iter()
            .any(|cmd| matches!(cmd, shuvarie_core::Command::CancelStream)),
        "the running turn is cut on the way out: {commands:?}"
    );
}

#[test]
fn quit_confirms_when_another_tab_is_open() {
    let (mut app, _receivers) = app_with_tabs(2);
    assert!(!app.any_agent_running(), "both tabs are idle");
    assert!(app.run_command(CommandAction::Quit, None).is_none());
    assert!(app.confirm_quit.open, "other tabs are worth a prompt");
    assert!(matches!(app.overlay, Overlay::ConfirmQuit));

    assert!(app.update(AppMessage::CancelQuit).is_empty());
    assert!(!app.confirm_quit.open);
    assert_eq!(app.tabs.len(), 2, "canceling keeps every tab");
    assert!(matches!(app.overlay, Overlay::None));
}

#[test]
fn typed_quit_goes_through_the_confirmation() {
    let (mut app, _receivers) = app_with_tabs(2);
    app.session.input.buffer.set("/quit");
    let effect = app.update(AppMessage::Session(SessionMessage::Text(
        TextAreaMessage::Submit,
    )));
    assert!(
        effect.is_empty(),
        "the slash command only raises the prompt"
    );
    assert!(app.confirm_quit.open);
    assert!(matches!(app.overlay, Overlay::ConfirmQuit));
    assert!(matches!(
        app.update(AppMessage::ConfirmQuit).as_slice(),
        [AppEffect::Quit]
    ));
}

#[test]
fn typed_exit_is_typed_quit() {
    let (mut app, _receivers) = app_with_tabs(2);
    app.session.input.buffer.set("/exit");
    let effect = app.update(AppMessage::Session(SessionMessage::Text(
        TextAreaMessage::Submit,
    )));
    assert!(
        effect.is_empty(),
        "the slash command only raises the prompt"
    );
    assert!(app.confirm_quit.open, "`/exit` asks like `/quit`");
    assert!(matches!(app.overlay, Overlay::ConfirmQuit));
    assert!(matches!(
        app.update(AppMessage::ConfirmQuit).as_slice(),
        [AppEffect::Quit]
    ));
}

fn live_model(id: &str) -> Model {
    Model {
        id: id.to_string(),
        name: Some(id.to_string()),
        context_length: Some(4096),
        description: None,
        r#type: None,
        created_at: None,
        owned_by: None,
        max_output_tokens: None,
        supports_tool_calls: None,
    }
}

/// A live model listing entry that carries its own display name.
fn named_live_model(id: &str, name: &str) -> Model {
    Model {
        name: Some(name.to_string()),
        ..live_model(id)
    }
}

/// Walks onboarding from its title page to the point where the first
/// provider has been submitted and its live models are pending.
fn onboard_pending_provider(app: &mut App) -> String {
    app.update(AppMessage::Welcome(WelcomeMessage::Advance));
    assert_eq!(app.welcome.stage, WelcomeStage::AddProvider);
    app.update(AppMessage::AddProvider(AddProviderMessage::OpenCustom));
    {
        let form = app.add_provider_form.as_mut().expect("the form is open");
        form.name.set("Local Ollama");
        form.kind.set("ollama");
    }
    app.update(AppMessage::AddProvider(AddProviderMessage::Submit));
    app.pending_model_pick
        .clone()
        .expect("submitting names the provider its model is pending for")
}

/// The connection state the core saves after `AddProvider`, as the
/// `ConfigSaved` reload would leave it: the provider exists and is active,
/// with no model yet.
fn connect_after_add(app: &mut App, id: &str) {
    app.ctx.connections.providers.insert(
        id.to_string(),
        shuvarie_core::ProviderConfig::new("Local Ollama", "ollama", None, None),
    );
    app.ctx.connections.active = Some(shuvarie_core::Active {
        provider: id.to_string(),
        model: None,
        variant: None,
        subagent_model: None,
    });
}

#[test]
fn onboarding_reaches_the_session_only_through_a_picked_model() {
    let mut app = app_with(Connections::default());
    assert!(app.welcome.open, "no providers: onboarding starts");
    assert_eq!(app.welcome.stage, WelcomeStage::Intro);
    assert!(matches!(app.overlay, Overlay::Welcome));

    // Any key press on the title page opens the first-provider form.
    let press = termina::event::KeyEvent::new(KeyCode::Char(' '), Modifiers::NONE);
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(press))),
        Some(AppMessage::Welcome(WelcomeMessage::Advance))
    ));
    let provider = onboard_pending_provider(&mut app);
    assert!(matches!(app.overlay, Overlay::AddProvider));
    assert!(app.add_provider_form.is_some(), "the form fills the screen");

    // The live model list pages on to the picker…
    connect_after_add(&mut app, &provider);
    app.update(AppMessage::ModelsLoaded {
        provider_name: provider.clone(),
        models: vec![live_model("llama3")],
    });
    assert_eq!(app.welcome.stage, WelcomeStage::ModelPicker);
    assert!(matches!(app.overlay, Overlay::ModelPicker));
    assert!(app.model_picker.open);

    // …choosing a model moves to the closing screen…
    app.update(AppMessage::ModelPicker(ModelPickerMessage::Select));
    assert_eq!(app.welcome.stage, WelcomeStage::AllSet);
    assert!(matches!(app.overlay, Overlay::Welcome));
    assert!(app.welcome.open, "the closing screen is still onboarding");

    // …and the next key press hands the screen to the session.
    app.update(AppMessage::Welcome(WelcomeMessage::Advance));
    assert!(!app.welcome.open);
    assert!(matches!(app.overlay, Overlay::None));
    assert!(
        app.add_provider_form.is_none(),
        "the flow's dialogs go with it"
    );
}

#[test]
fn escaping_the_first_form_page_walks_back_to_the_title() {
    let mut app = app_with(Connections::default());
    app.update(AppMessage::Welcome(WelcomeMessage::Advance));
    assert_eq!(app.welcome.stage, WelcomeStage::AddProvider);

    app.update(AppMessage::AddProvider(AddProviderMessage::Cancel));
    assert_eq!(app.welcome.stage, WelcomeStage::Intro, "back to the title");
    assert!(matches!(app.overlay, Overlay::Welcome));
    assert!(
        app.add_provider_form.is_none(),
        "the half-filled form is dropped"
    );
    assert!(app.welcome.open, "onboarding is still running");
}

#[test]
fn escape_asks_to_quit_from_the_title_but_stays_the_forms_key() {
    let esc = || termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
    let mut app = app_with(Connections::default());

    // The title page: Esc reaches the quit prompt through the router.
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(esc()))),
        Some(AppMessage::Welcome(WelcomeMessage::RequestQuit))
    ));
    app.update(AppMessage::Welcome(WelcomeMessage::RequestQuit));
    assert!(app.confirm_quit.open, "Esc opens the prompt over the title");

    // Cancelling drops back onto the page it was asked from.
    app.update(AppMessage::CancelQuit);
    assert!(matches!(app.overlay, Overlay::Welcome));
    assert_eq!(app.welcome.stage, WelcomeStage::Intro);

    // The form page: Esc is still the form's own key, and walks back.
    app.update(AppMessage::Welcome(WelcomeMessage::Advance));
    assert_eq!(app.welcome.stage, WelcomeStage::AddProvider);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(esc())))
        .expect("the form captures Esc");
    assert!(matches!(
        msg,
        AppMessage::AddProvider(AddProviderMessage::Cancel)
    ));
    app.update(msg);
    assert_eq!(app.welcome.stage, WelcomeStage::Intro);
    assert!(
        !app.confirm_quit.open,
        "the form's Esc cancels the form, it does not ask to quit"
    );
}

#[test]
fn a_provider_with_no_models_skips_the_picker() {
    let mut app = app_with(Connections::default());
    let provider = onboard_pending_provider(&mut app);

    app.update(AppMessage::ModelsLoaded {
        provider_name: provider,
        models: Vec::new(),
    });
    assert_eq!(app.welcome.stage, WelcomeStage::AllSet);
    assert!(!app.model_picker.open, "there was nothing to choose");
}

#[test]
fn a_failed_model_list_returns_to_the_form_with_the_error() {
    let mut app = app_with(Connections::default());
    let provider = onboard_pending_provider(&mut app);

    app.update(AppMessage::ModelsError {
        provider_name: provider,
        error: "unauthorized".into(),
    });
    assert_eq!(app.welcome.stage, WelcomeStage::AddProvider);
    assert!(matches!(app.overlay, Overlay::AddProvider));
    let error = app
        .add_provider_form
        .as_ref()
        .unwrap()
        .error
        .clone()
        .expect("the failure is shown where it can be corrected");
    assert!(error.contains("unauthorized"), "{error}");
}

#[test]
fn ctrl_c_quits_from_the_form_and_picker_pages() {
    let key = termina::event::KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL);
    for stage in [WelcomeStage::AddProvider, WelcomeStage::ModelPicker] {
        let mut app = app_with(Connections::default());
        let provider = onboard_pending_provider(&mut app);
        connect_after_add(&mut app, &provider);
        if stage == WelcomeStage::ModelPicker {
            app.update(AppMessage::ModelsLoaded {
                provider_name: provider,
                models: vec![live_model("llama3")],
            });
        }
        assert_eq!(app.welcome.stage, stage);

        assert!(
            matches!(
                app.map_event(Event::Terminal(TermEvent::Key(key))),
                Some(AppMessage::Welcome(WelcomeMessage::RequestQuit))
            ),
            "Ctrl+C on {stage:?}"
        );
        app.update(AppMessage::Welcome(WelcomeMessage::RequestQuit));
        assert!(app.confirm_quit.open, "{stage:?}: the quit prompt opens");

        // Cancelling drops the page back under the prompt.
        app.update(AppMessage::CancelQuit);
        assert_eq!(app.welcome.stage, stage);
        assert!(matches!(app.overlay, ref o if *o == welcome_overlay(stage)));
        assert!(
            app.welcome.open,
            "{stage:?}: onboarding survives the prompt"
        );
    }
}

#[test]
fn onboarding_paints_its_own_page_and_no_session() {
    let mut app = app_with(Connections::default());
    app.session.update(SessionMessage::ShowError {
        error: "SESSION-MARKER".into(),
    });
    // The page arrives by sweeping in, so the test reads it once it has landed.
    app.welcome.settle();

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| app.view(frame, frame.area()))
        .unwrap();
    let screen: String = (0..24)
        .map(|y| {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(screen.contains("Press any key to continue"), "{screen}");
    assert!(
        !screen.contains("SESSION-MARKER"),
        "the session is not painted under onboarding"
    );
}

/// The `/screensaver` scene is the onboarding title's artwork over a live
/// session, so it is raised and dismissed rather than paged through.
#[test]
fn the_screensaver_command_raises_the_scene_over_the_session() {
    let mut app = app_with(connected());
    active_session(&mut app);

    app.run_command(CommandAction::Screensaver, None);
    assert!(matches!(app.overlay, Overlay::Screensaver));
    assert!(app.screensaver.is_open());

    // Any key press dismisses it: the session takes the screen back, with
    // nothing about the detour left behind.
    let key = termina::event::KeyEvent::new(KeyCode::Char('q'), termina::event::Modifiers::NONE);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(key)))
        .expect("the scene maps the key");
    app.update(msg);
    assert!(!app.screensaver.is_open());
    assert!(matches!(app.overlay, Overlay::None));
    assert!(
        app.session.session_id.is_some(),
        "the scene does not disturb the session"
    );
}

#[test]
fn ctrl_c_over_the_scene_asks_to_quit_and_cancel_returns_to_it() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.run_command(CommandAction::Screensaver, None);

    let ctrl_c =
        termina::event::KeyEvent::new(KeyCode::Char('c'), termina::event::Modifiers::CONTROL);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(ctrl_c)))
        .expect("the scene maps Ctrl+C");
    app.update(msg);
    assert!(app.confirm_quit.open, "Ctrl+C opens the quit prompt");
    assert!(matches!(app.overlay, Overlay::ConfirmQuit));
    assert!(app.screensaver.is_open(), "the scene stays up underneath");

    app.update(AppMessage::CancelQuit);
    assert!(
        matches!(app.overlay, Overlay::Screensaver),
        "cancelling lands back on the scene, not in the session"
    );
    assert!(app.screensaver.is_open());
}

/// The scene sweeps in over the session — the plate with it — and stands on its
/// own page once it has landed. What `App::view` paints under it while it
/// arrives is the screen the wipe has to cover; with the page down there is
/// nothing left to cover, so the session stops repainting.
#[test]
fn the_scene_wipes_the_session_away_as_it_sweeps_in() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.session.update(SessionMessage::ShowError {
        error: "SESSION-MARKER".into(),
    });

    let screen = |app: &App| {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| app.view(frame, frame.area()))
            .unwrap();
        (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let session = screen(&app);
    assert!(
        session.contains("SESSION-MARKER"),
        "the session is on screen before the scene goes up: {session}"
    );

    app.run_command(CommandAction::Screensaver, None);
    // Held at the start of its entrance: the phase is otherwise the wall clock's
    // to pick.
    app.screensaver.hold_at_start();
    let sweeping = screen(&app);
    assert!(
        sweeping.contains("SESSION-MARKER"),
        "the scene arrives over the session, so what it covers is still there: {sweeping}"
    );
    assert!(
        !sweeping.contains("Press any key to exit"),
        "and has not reached the page's own caption yet: {sweeping}"
    );

    app.screensaver.settle();
    let settled = screen(&app);
    assert!(settled.contains("Press any key to exit"), "{settled}");
    assert!(
        !settled.contains("SESSION-MARKER"),
        "and the session is gone once the page has landed: {settled}"
    );
}

/// A terminal on the other side of light and dark from the theme would show
/// through every cell the page leaves unpainted, so what is left of the
/// terminal once the page has painted takes the cover: with the two
/// disagreeing nothing on screen is left to the terminal, and with them
/// agreeing nothing is covered.
#[test]
fn the_session_page_is_covered_when_the_terminal_and_the_theme_disagree() {
    let mut app = app_with(connected());
    active_session(&mut app);

    // What the view painted, read off the frame's own buffer (the backend's
    // lacks the tail of every wide symbol: the diff skips those cells).
    let painted = |app: &App| {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let mut painted = None;
        terminal
            .draw(|frame| {
                app.view(frame, frame.area());
                painted = Some(frame.buffer_mut().clone());
            })
            .unwrap();
        painted.expect("the frame painted")
    };
    let unpainted = |buffer: &Buffer| {
        buffer
            .content()
            .iter()
            .filter(|cell| cell.bg == Color::Reset)
            .count()
    };

    let covered = {
        let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (255, 255, 255));
        assert!(
            theme::session_cover().is_some(),
            "the dark page under a light terminal takes a cover"
        );
        unpainted(&painted(&app))
    };
    assert_eq!(covered, 0, "the cover reaches every cell of the page");

    let uncovered = {
        let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (12, 12, 14));
        assert_eq!(
            theme::session_cover(),
            None,
            "an agreeing terminal needs no cover"
        );
        unpainted(&painted(&app))
    };
    assert!(
        uncovered > 0,
        "and the page's gaps stay the terminal's: {uncovered}"
    );
}

/// Onboarding owns the whole screen and paints nothing beside its own page,
/// so a scene raised over it would never reach the terminal.
#[test]
fn the_scene_is_never_raised_over_onboarding() {
    let mut app = app_with(Connections::default());
    assert!(app.welcome.open, "no providers: onboarding is running");

    app.run_command(CommandAction::Screensaver, None);
    assert!(!app.screensaver.is_open());
    assert!(matches!(app.overlay, Overlay::Welcome));
}

#[tokio::test]
async fn ctrl_t_maps_to_cycle_variant_and_sends_the_command() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    let key = termina::event::KeyEvent::new(KeyCode::Char('t'), termina::event::Modifiers::CONTROL);
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(key))),
        Some(AppMessage::CycleModelVariant)
    ));
    app.update(AppMessage::CycleModelVariant);
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::CycleVariant
    ));
}

#[test]
fn ctrl_m_opens_the_command_menu() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let key = termina::event::KeyEvent::new(KeyCode::Char('m'), termina::event::Modifiers::CONTROL);
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(key))),
        Some(AppMessage::OpenCommandMenu)
    ));
    app.update(AppMessage::OpenCommandMenu);
    assert!(app.command_menu.open, "the menu opens");
    assert!(matches!(app.overlay, Overlay::CommandMenu));
}

#[test]
fn resized_tracks_sidebar_width_for_toggle() {
    let mut app = app_with(connected());
    assert!(!app.session.sidebar.collapsed_at(200), "wide default");
    app.update(AppMessage::Resized { rows: 24, cols: 50 });
    assert!(app.session.sidebar.collapsed_at(50), "narrow auto-collapse");
    app.update(AppMessage::Session(SessionMessage::Sidebar(
        SidebarMessage::Toggle,
    )));
    assert!(
        !app.session.sidebar.collapsed_at(50),
        "toggle expands on the narrow screen"
    );
    assert!(
        !app.session.sidebar.collapsed_at(200),
        "manual override sticks across widths"
    );
}

#[test]
fn provider_popup_scrolls_only_once_the_highlight_leaves_the_page() {
    let mut app = app_with(Connections::default());
    // The ordinary popup flow, not the onboarding page: onboarding fills
    // the viewport, so its list is a different height.
    app.welcome.close();
    let area = Rect::new(0, 0, 120, 40);
    let viewport = usize::from(
        crate::tui::add_provider::list_height(
            area,
            crate::tui::add_provider::AddProviderStage::Select,
            false,
        )
        .expect("room for a list"),
    );
    let providers: Vec<_> = shuvarie_core::catalog::providers()
        .into_iter()
        .take(viewport + 4)
        .collect();
    assert!(
        providers.len() > viewport + 1,
        "the embedded catalog must overflow the dialog: {} providers",
        providers.len()
    );
    // Show the online source, so the snapshot below is the whole list and
    // the test knows exactly how long it is.
    app.registries.entries.insert(
        shuvarie_core::catalog::SELUNE_REGISTRY.to_string(),
        shuvarie_core::RegistryEntry {
            remote_first: true,
            ..Default::default()
        },
    );
    app.open_add_provider();
    // The render loop's per-frame sync, standing in for the SIGWINCH event
    // a freshly opened popup never saw.
    app.set_viewport(area);
    app.update(AppMessage::RegistryLoaded {
        registry: shuvarie_core::catalog::SELUNE_REGISTRY.to_string(),
        providers,
    });

    // Walking down, the highlight stays inside the page until it reaches
    // the last visible row...
    for _ in 0..viewport - 2 {
        app.update(AppMessage::AddProvider(AddProviderMessage::Next));
        let form = app.add_provider_form.as_ref().unwrap();
        assert_eq!(form.offset, 0, "the highlight is still on the first page");
    }
    assert_eq!(
        app.add_provider_form.as_ref().unwrap().selected,
        viewport - 1,
        "the highlight reached the last row of the first page"
    );

    // ...and the next step scrolls the list on by one row instead of
    // pinning the highlight to the bottom of a stale page.
    app.update(AppMessage::AddProvider(AddProviderMessage::Next));
    let form = app.add_provider_form.as_ref().unwrap();
    assert_eq!((form.selected, form.offset), (viewport, 1));
}

#[test]
fn todo_command_opens_the_popup_and_escape_closes_it() {
    let (mut app, _rx) = app_with_rx(connected());
    active_session(&mut app);
    app.session
        .update(SessionMessage::Chat(ChatMessage::ToolFinished {
            name: "todo".into(),
            ok: true,
            output: "Todos (0/2 done)\n  #1 [ ] plan it\n  #2 [~] write tests".into(),
            parent: None,
            file_change: None,
            streams: None,
            duration_ms: 0,
            call_id: None,
        }));

    app.run_command(CommandAction::OpenTodos, None);
    assert!(matches!(app.overlay, Overlay::Todos));
    assert!(
        app.todo_popup.open,
        "the popup snapshots the session's list"
    );

    let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(key)))
        .expect("the overlay captures the key");
    assert!(matches!(msg, AppMessage::Todos(TodoMessage::Close)));
    app.update(msg);
    assert!(matches!(app.overlay, Overlay::None));
    assert!(!app.todo_popup.open);
}

#[test]
fn peak_table_command_opens_the_popup_and_escape_closes_it() {
    let (scheduled, model) = scheduled_model();
    let (mut app, _rx) = app_with_rx(connection_on(&scheduled, &model));
    active_session(&mut app);

    app.run_command(CommandAction::PeakTable, None);
    assert!(matches!(app.overlay, Overlay::PeakTable));
    assert!(app.peak_table.open, "the popup snapshots the schedule");

    // `t` switches the clock the time columns are rendered in; the popup
    // keeps its windows across the switch.
    let key = termina::event::KeyEvent::new(KeyCode::Char('t'), termina::event::Modifiers::NONE);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(key)))
        .expect("the overlay captures the key");
    assert!(matches!(
        msg,
        AppMessage::PeakTable(PeakTableMessage::CycleZone)
    ));
    app.update(msg);
    assert_eq!(app.peak_table.zone(), crate::tui::peak_table::PeakZone::Utc);
    assert!(matches!(app.overlay, Overlay::PeakTable), "still open");

    let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(key)))
        .expect("the overlay captures the key");
    assert!(matches!(
        msg,
        AppMessage::PeakTable(PeakTableMessage::Close)
    ));
    app.update(msg);
    assert!(matches!(app.overlay, Overlay::None));
    assert!(!app.peak_table.open);
}

#[test]
fn peak_table_command_without_a_schedule_reports_why() {
    let (mut app, _rx) = app_with_rx(connected());
    active_session(&mut app);

    // Anthropic declares no peak windows, so the command is unavailable —
    // but typing it by hand must say so instead of opening an empty table.
    app.run_command(CommandAction::PeakTable, None);
    assert!(matches!(app.overlay, Overlay::None));
    assert!(!app.peak_table.open);
    assert_eq!(
        app.session.error.as_deref(),
        Some("the active model has no peak/off-peak pricing")
    );
}

#[test]
fn peak_table_is_offered_only_while_a_schedule_applies() {
    let (mut app, _rx) = app_with_rx(connected());
    active_session(&mut app);
    app.update(AppMessage::OpenCommandMenu);
    assert!(
        !app.command_menu.available(CommandAction::PeakTable),
        "no schedule, no table to show"
    );

    let (scheduled, model) = scheduled_model();
    let (mut app, _rx) = app_with_rx(connection_on(&scheduled, &model));
    active_session(&mut app);
    app.update(AppMessage::OpenCommandMenu);
    assert!(app.command_menu.available(CommandAction::PeakTable));
}

#[test]
fn images_command_opens_the_media_viewer() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    // No images: the command is a no-op (the session shows a status
    // notice — covered at the session level).
    app.run_command(CommandAction::Images, None);
    assert!(matches!(app.overlay, Overlay::None));
    assert!(rx.try_recv().is_err(), "nothing sent without images");
    // TurnStarted delivers a turn with an image; the command now opens
    // the viewer on the session's most recent image.
    app.session.update(SessionMessage::TurnStarted {
        content: "hi".into(),
        attachments: vec![shuvarie_llm::Attachment {
            kind: shuvarie_llm::AttachmentKind::Image,
            name: "shot.png".into(),
            media_type: "image/png".into(),
            size: 2048,
            sha256: "sha_x".into(),
        }],
        steered: false,
    });
    app.run_command(CommandAction::Images, None);
    assert!(matches!(app.overlay, Overlay::MediaViewer));
    assert!(app.media_view.is_open());
    assert!(
        matches!(
            rx.try_recv().unwrap(),
            shuvarie_core::Command::LoadAttachmentMedia { .. }
        ),
        "the viewer fetches the image's bytes"
    );
}

/// The hint bar shows the session's error in place of its key hints;
/// `/clearerr` is the way back to the hints, and it drops nothing else.
#[test]
fn the_clearerr_command_dismisses_the_hint_bar_error() {
    let (mut app, _rx) = app_with_rx(connected());
    active_session(&mut app);
    app.session.update(SessionMessage::ShowError {
        error: "ERR-MARKER".into(),
    });
    app.session.update(SessionMessage::ShowStatus {
        status: "STATUS-MARKER".into(),
    });

    let painted = |app: &App| {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| app.view(frame, frame.area()))
            .unwrap();
        (0..30)
            .map(|y| {
                (0..120)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let screen = painted(&app);
    assert!(screen.contains("ERR-MARKER"), "{screen}");
    assert!(
        !screen.contains(hint_label("Ctrl+M").as_ref()),
        "the error replaces the key hints: {screen}"
    );

    // Typed like any other slash command.
    for ch in "/clearerr".chars() {
        app.update(AppMessage::Session(SessionMessage::Text(
            TextAreaMessage::Input(ch),
        )));
    }
    app.update(AppMessage::Session(SessionMessage::Text(
        TextAreaMessage::Submit,
    )));

    assert!(app.session.error.is_none(), "the error is dismissed");
    let screen = painted(&app);
    assert!(!screen.contains("ERR-MARKER"), "{screen}");
    assert!(
        screen.contains(hint_label("Ctrl+M").as_ref()),
        "the key hints are back: {screen}"
    );
    assert!(
        screen.contains("STATUS-MARKER"),
        "the status row is left alone: {screen}"
    );
}

#[tokio::test]
async fn attach_command_opens_the_finder_and_asks_core_for_a_ranking() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    // Argless (the Ctrl+M menu launch): the dialog opens centred over the
    // workspace root — sent absolute, so the core indexes exactly that
    // tree — and its first ranking request leaves immediately.
    let workspace = app.attach_roots().workspace;
    app.run_command(CommandAction::Attach, None);
    assert!(matches!(app.overlay, Overlay::Attach));
    assert!(app.attach.open);
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SearchAttachments { token: 0, dir: Some(ref dir), ref query }
            if Path::new(dir) == workspace && query.is_empty()
    ));
    // Its reply fills the list; Enter attaches the highlighted file to the
    // composer's pending strip, closes the dialog, and probes the new chip.
    app.update(AppMessage::Attach(AttachMessage::Candidates {
        token: 0,
        items: vec!["docs/plan.pdf".into()],
        error: None,
    }));
    app.update(AppMessage::Attach(AttachMessage::Accept));
    assert!(!app.attach.open);
    assert!(matches!(app.overlay, Overlay::None));
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::ProbeAttachments { paths, .. }
            if paths == vec!["docs/plan.pdf".to_string()]
    ));
    // The chip is the composer's, and the prompt sends it.
    assert_eq!(
        app.session.pending_paths(),
        vec!["docs/plan.pdf".to_string()]
    );
    // `/attach <dir>` searches that directory instead of the root.
    app.run_command(CommandAction::Attach, Some("docs".into()));
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SearchAttachments { dir: Some(ref dir), .. }
            if Path::new(dir) == workspace.join("docs")
    ));
    // Escape closes without attaching anything.
    app.update(AppMessage::Attach(AttachMessage::Close));
    assert!(!app.attach.open);
    assert!(matches!(app.overlay, Overlay::None));
}

#[tokio::test]
async fn typing_in_the_attach_dialog_reranks_through_the_core() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.run_command(CommandAction::Attach, None);
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SearchAttachments { token: 0, .. }
    ));
    // A keystroke is a new query: the dialog asks core to re-rank it, which
    // is what makes the one-character query a real search.
    app.update(AppMessage::Attach(AttachMessage::Input('z')));
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SearchAttachments { token: 1, query, .. } if query == "z"
    ));
    // The answer is the list; no further request is owed for that query.
    app.update(AppMessage::Attach(AttachMessage::Candidates {
        token: 1,
        items: vec!["zeta.md".into()],
        error: None,
    }));
    assert!(rx.try_recv().is_err(), "the query is answered");
    app.close_overlay();
    assert!(!app.attach.open);
}

#[tokio::test]
async fn ctrl_d_opens_the_directory_prompt_and_reroots_the_picker() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.run_command(CommandAction::Attach, None);
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SearchAttachments { token: 0, .. }
    ));
    // Ctrl+D opens the prompt over the picker, prefilled with the current
    // root, and the picker keeps its keys until the prompt is answered.
    let ctrl_d =
        termina::event::KeyEvent::new(KeyCode::Char('d'), termina::event::Modifiers::CONTROL);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(ctrl_d)))
        .expect("the dialog maps Ctrl+D");
    assert!(matches!(msg, AppMessage::Attach(AttachMessage::EditDir)));
    app.update(msg);
    assert!(matches!(app.overlay, Overlay::AttachDir));
    assert!(app.attach_dir.open);
    assert_eq!(app.attach_dir.buffer.value, ".", "prefilled with the root");
    // The prompt asks the core for hints on the text it opened with.
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::ListDirectories { token: 0, ref path } if path == "."
    ));
    // Keys now edit the prompt, not the picker.
    let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(key))),
        Some(AppMessage::AttachDir(DirPromptMessage::Cancel))
    ));
    // Escape goes back to the still-open picker without re-ranking.
    app.update(AppMessage::AttachDir(DirPromptMessage::Cancel));
    assert!(matches!(app.overlay, Overlay::Attach));
    assert!(!app.attach_dir.open);
    assert!(rx.try_recv().is_err(), "the root did not change");
    // A new directory is re-ranked straight away.
    app.update(AppMessage::Attach(AttachMessage::EditDir));
    app.attach_dir.buffer.set(&dir.path().to_string_lossy());
    app.update(AppMessage::AttachDir(DirPromptMessage::Submit));
    assert!(matches!(app.overlay, Overlay::Attach), "back to the picker");
    assert!(!app.attach_dir.open);
    // The reopened prompt asked for hints on its own prefill first; the
    // re-ranking request follows it.
    let sent = take_commands(&mut rx);
    assert!(
        sent.iter()
            .any(|cmd| matches!(cmd, shuvarie_core::Command::ListDirectories { .. })),
        "the prompt hints on open"
    );
    assert!(matches!(
        sent.last(),
        Some(shuvarie_core::Command::SearchAttachments { dir: Some(searched), query, .. })
            if Path::new(searched) == dir.path() && query.is_empty()
    ));
    // A path that is not a directory keeps the prompt open with the reason.
    app.update(AppMessage::Attach(AttachMessage::EditDir));
    app.attach_dir.buffer.set("definitely-not-a-directory-xyz");
    app.update(AppMessage::AttachDir(DirPromptMessage::Submit));
    assert!(matches!(app.overlay, Overlay::AttachDir));
    assert!(app.attach_dir.open);
    assert!(
        app.attach_dir
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("not a directory:")),
        "{:?}",
        app.attach_dir.error
    );
    // The refused text still asks for hints (typing always does), but the
    // picker is never re-rooted onto a path that is not a directory.
    let sent = take_commands(&mut rx);
    assert!(
        sent.iter()
            .all(|cmd| matches!(cmd, shuvarie_core::Command::ListDirectories { .. })),
        "{sent:?}"
    );
}

#[tokio::test]
async fn the_directory_prompt_hints_and_completes_paths() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path();
    std::fs::create_dir(root.join("docs")).unwrap();
    std::fs::create_dir(root.join("docs-old")).unwrap();
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.open_attach_finder(Some(root.to_string_lossy().into_owned()));
    rx.try_recv().expect("the picker's ranking request");
    app.update(AppMessage::Attach(AttachMessage::EditDir));
    assert!(matches!(app.overlay, Overlay::AttachDir));
    // The prompt's opening hint request is answered by the core.
    rx.try_recv().expect("the prompt's hint request");
    // Typing a partial path asks the core for its completions.
    let typed = format!("{}/doc", root.to_string_lossy());
    app.attach_dir.buffer.set(&typed);
    app.update(AppMessage::AttachDir(DirPromptMessage::Next));
    let token = match take_commands(&mut rx).pop() {
        Some(shuvarie_core::Command::ListDirectories { token, path }) => {
            assert_eq!(path, typed, "the typed text travels as-is");
            token
        }
        other => panic!("expected a directory hint request: {other:?}"),
    };
    app.update(AppMessage::AttachDir(DirPromptMessage::Hints {
        token,
        items: vec![
            format!("{}/docs", root.to_string_lossy()),
            format!("{}/docs-old", root.to_string_lossy()),
        ],
    }));
    // Tab completes the highlighted hint into the input line.
    app.update(AppMessage::AttachDir(DirPromptMessage::AcceptHint));
    assert_eq!(
        app.attach_dir.buffer.value,
        format!("{}/docs", root.to_string_lossy())
    );
    // Enter accepts it: the picker re-roots at the completed directory.
    app.update(AppMessage::AttachDir(DirPromptMessage::Submit));
    assert!(matches!(app.overlay, Overlay::Attach));
    let sent = take_commands(&mut rx);
    assert!(matches!(
        sent.last(),
        Some(shuvarie_core::Command::SearchAttachments { dir, .. })
            if dir.as_deref() == Some(format!("{}/docs", root.to_string_lossy()).as_str())
    ));
}

#[tokio::test]
async fn manage_attachments_adds_reorders_and_removes_strip_rows() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    for path in ["docs/plan.pdf", "shots/ui.png"] {
        app.update(AppMessage::Session(SessionMessage::Attach {
            path: path.into(),
        }));
    }
    take_commands(&mut rx);
    // `/manage-attachments` opens a dialog over the strip rather than a
    // picker: nothing is sent, and the chips stay where they are.
    app.run_command(CommandAction::ManageAttachments, None);
    assert!(matches!(app.overlay, Overlay::ManageAttachments));
    assert!(app.manage_attachments.open);
    assert_eq!(
        app.session.pending_paths(),
        vec!["docs/plan.pdf".to_string(), "shots/ui.png".to_string()]
    );
    assert!(take_commands(&mut rx).is_empty());
    // Ctrl+A is `/attach` from inside the dialog: the same finder, stacked
    // over a dialog that stays open underneath.
    let ctrl_a =
        termina::event::KeyEvent::new(KeyCode::Char('a'), termina::event::Modifiers::CONTROL);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(ctrl_a)))
        .expect("the dialog maps Ctrl+A");
    assert!(matches!(
        msg,
        AppMessage::ManageAttachments(ManageAttachmentsMessage::Add)
    ));
    app.update(msg);
    assert!(matches!(app.overlay, Overlay::Attach));
    assert!(
        app.manage_attachments.open,
        "the dialog survives the detour"
    );
    assert!(matches!(
        take_commands(&mut rx).last(),
        Some(shuvarie_core::Command::SearchAttachments { .. })
    ));
    // The pick appends to the strip and returns to the dialog, which probes
    // the longer set.
    app.update(AppMessage::Attach(AttachMessage::Candidates {
        token: 0,
        items: vec!["notes.md".into()],
        error: None,
    }));
    app.update(AppMessage::Attach(AttachMessage::Accept));
    assert!(matches!(app.overlay, Overlay::ManageAttachments));
    assert!(!app.attach.open);
    assert_eq!(
        app.session.pending_paths(),
        vec![
            "docs/plan.pdf".to_string(),
            "shots/ui.png".to_string(),
            "notes.md".to_string()
        ]
    );
    assert!(matches!(
        take_commands(&mut rx).last(),
        Some(shuvarie_core::Command::ProbeAttachments { paths, .. }) if paths.len() == 3
    ));
    // Escape from the finder steps back to the dialog too, without adding.
    app.update(AppMessage::ManageAttachments(ManageAttachmentsMessage::Add));
    assert!(matches!(app.overlay, Overlay::Attach));
    app.update(AppMessage::Attach(AttachMessage::Close));
    assert!(matches!(app.overlay, Overlay::ManageAttachments));
    assert_eq!(app.session.pending_paths().len(), 3);
    // Ctrl+Up moves the highlighted row up, and the cursor rides with it.
    app.update(AppMessage::ManageAttachments(
        ManageAttachmentsMessage::Next,
    ));
    let ctrl_up = termina::event::KeyEvent::new(KeyCode::Up, termina::event::Modifiers::CONTROL);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(ctrl_up)))
        .expect("the dialog maps Ctrl+Up");
    app.update(msg);
    assert_eq!(
        app.session.pending_paths(),
        vec![
            "shots/ui.png".to_string(),
            "docs/plan.pdf".to_string(),
            "notes.md".to_string()
        ]
    );
    assert!(matches!(
        take_commands(&mut rx).last(),
        Some(shuvarie_core::Command::ProbeAttachments { paths, .. })
            if paths.first().is_some_and(|path| path == "shots/ui.png")
    ));
    // Delete drops the highlighted row.
    app.update(AppMessage::ManageAttachments(
        ManageAttachmentsMessage::Remove,
    ));
    assert_eq!(
        app.session.pending_paths(),
        vec!["docs/plan.pdf".to_string(), "notes.md".to_string()]
    );
    take_commands(&mut rx);
    // Closing leaves the edited strip behind for the next prompt.
    app.update(AppMessage::ManageAttachments(
        ManageAttachmentsMessage::Close,
    ));
    assert!(matches!(app.overlay, Overlay::None));
    assert!(!app.manage_attachments.open);
    assert_eq!(
        app.session.pending_paths(),
        vec!["docs/plan.pdf".to_string(), "notes.md".to_string()]
    );
}

#[test]
fn the_manage_dialog_paints_the_strip_over_the_composer() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.update(AppMessage::Session(SessionMessage::Attach {
        path: "docs/plan.pdf".into(),
    }));
    app.run_command(CommandAction::ManageAttachments, None);

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| app.view(frame, frame.area()))
        .unwrap();
    let screen: String = (0..30)
        .map(|y| {
            (0..100)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(screen.contains("Attachments (1)"), "{screen}");
    // The row is the composer's own chip, painted by the composer's strip
    // (a dropped path is labelled by its file name).
    assert!(screen.contains("plan.pdf"), "{screen}");
    assert!(screen.contains(hint_label("Ctrl+A").as_ref()), "{screen}");
    assert!(screen.contains("remove"), "{screen}");
}

#[tokio::test]
async fn title_command_with_args_sends_set_title() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.run_command(CommandAction::EditTitle, Some("New name".into()));
    let cmd = rx.recv().await.unwrap();
    assert!(matches!(
        cmd,
        shuvarie_core::Command::SetTitle { ref title } if title == "New name"
    ));
}

#[test]
fn title_command_without_args_opens_popup_prefilled() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.session.session_title = Some("Old title".into());
    app.run_command(CommandAction::EditTitle, None);
    assert!(matches!(app.overlay, Overlay::TitleEdit));
    assert!(app.title_popup.open);
    assert_eq!(app.title_popup.buffer.value, "Old title");
    assert!(rx.try_recv().is_err(), "no command sent until submit");
}

#[tokio::test]
async fn title_popup_submit_sends_set_title_and_closes() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.session.session_title = Some("Old title".into());
    app.run_command(CommandAction::EditTitle, None);
    app.update(AppMessage::TitlePopup(TitleMessage::Input('!')));
    app.update(AppMessage::TitlePopup(TitleMessage::Submit));
    assert!(!app.title_popup.open);
    assert!(matches!(app.overlay, Overlay::None));
    let cmd = rx.recv().await.unwrap();
    assert!(matches!(
        cmd,
        shuvarie_core::Command::SetTitle { ref title } if title == "Old title!"
    ));
}

#[test]
fn title_command_without_session_shows_error() {
    let (mut app, mut rx) = app_with_rx(connected());
    app.welcome.close();
    app.overlay = Overlay::None;
    app.run_command(CommandAction::EditTitle, None);
    assert!(matches!(app.overlay, Overlay::None), "popup stays closed");
    assert!(!app.title_popup.open);
    assert!(app.session.error.is_some(), "error is shown");
    assert!(rx.try_recv().is_err());
}

#[test]
fn title_edit_overlay_captures_keys() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.session.session_title = Some("Old".into());
    app.run_command(CommandAction::EditTitle, None);
    let key = termina::event::KeyEvent::new(KeyCode::Char('z'), termina::event::Modifiers::NONE);
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(key))),
        Some(AppMessage::TitlePopup(TitleMessage::Input('z')))
    ));
    app.update(AppMessage::TitlePopup(TitleMessage::Input('z')));
    app.update(AppMessage::TitlePopup(TitleMessage::Submit));
    assert!(!app.title_popup.open);
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SetTitle { ref title } if title == "Oldz"
    ));
    // The header only moves when the core echoes the change back.
    assert_eq!(app.session.session_title.as_deref(), Some("Old"));
    app.update(AppMessage::SessionTitleChanged {
        id: app.session.session_id.unwrap(),
        title: "Oldz".into(),
    });
    assert_eq!(app.session.session_title.as_deref(), Some("Oldz"));
}

#[test]
fn session_title_changed_event_updates_header() {
    let mut app = app_with(connected());
    active_session(&mut app);
    app.session.session_title = Some("Before".into());
    app.update(AppMessage::SessionTitleChanged {
        id: app.session.session_id.unwrap(),
        title: "After".into(),
    });
    assert_eq!(app.session.session_title.as_deref(), Some("After"));
}

/// A failed background title draft lands in the status bar (not the error
/// banner): the session keeps its title and the row carries the message.
#[test]
fn title_error_event_shows_in_the_status_bar() {
    let mut app = app_with(connected());
    active_session(&mut app);
    let tab = app.tabs[app.active_index()].id;
    let msg = app
        .map_core_event(
            tab,
            CoreEvent::TitleError {
                error: "title failed: HTTP 401".into(),
            },
        )
        .expect("title error maps to a message");
    app.update(msg);
    let status = app.session.status.as_deref().unwrap_or_default();
    assert!(status.contains("HTTP 401"), "status bar: {status:?}");
    assert!(app.session.error.is_none(), "not the error banner");
}

#[test]
fn scenes_loaded_opens_the_warning_popup_on_conflicts() {
    let mut app = app_with(connected());
    app.update(AppMessage::ScenesLoaded {
        scenes: vec![shuvarie_core::scenes::SceneListEntry {
            id: Some("Plan".into()),
            name: "Plan".into(),
            description: None,
            switchable: true,
        }],
        default: None,
        warnings: vec!["scene `Plan` is defined multiple times".into()],
    });
    assert_eq!(app.scene_entries.len(), 1);
    assert!(app.warning.open, "the conflict warning surfaces as a popup");
}

#[test]
fn scenes_loaded_without_warnings_keeps_the_popup_closed() {
    let mut app = app_with(connected());
    app.update(AppMessage::ScenesLoaded {
        scenes: Vec::new(),
        default: None,
        warnings: Vec::new(),
    });
    assert!(!app.warning.open);
    assert!(app.scene_entries.is_empty());
}

fn connected_variant() -> Connections {
    let mut connections = Connections::default();
    let provider = shuvarie_core::ProviderConfig::new("Ollama Cloud", "ollama", None, None)
        .with_catalog(Some("ollama-cloud"));
    connections
        .providers
        .insert("ollama-cloud".into(), provider);
    connections.active = Some(shuvarie_core::Active {
        provider: "ollama-cloud".into(),
        model: Some("glm-5.3-flash".into()),
        variant: None,
        subagent_model: None,
    });
    connections
}

#[test]
fn catalog_variants_resolves_the_tagged_ollama_cloud_model() {
    let declared = catalog_model_variants("ollama-cloud", "glm-5.3-flash");
    assert!(
        !declared.is_empty(),
        "the fixture model must declare variants"
    );
    assert_eq!(catalog_variants(&connected_variant()), Some(declared));
}

#[test]
fn catalog_variants_is_none_for_a_model_without_variants() {
    let mut connections = connected();
    connections.active.as_mut().unwrap().model = Some(catalog_model_without_variants("anthropic"));
    assert_eq!(catalog_variants(&connections), None);
    assert_eq!(catalog_variants(&Connections::default()), None);
}

#[tokio::test]
async fn variant_command_with_a_valid_argument_sends_select_variant() {
    let variants = catalog_model_variants("ollama-cloud", "glm-5.3-flash");
    let pick = variants
        .last()
        .expect("the fixture model must declare variants")
        .clone();
    let (mut app, mut rx) = app_with_rx(connected_variant());
    active_session(&mut app);
    app.run_command(CommandAction::OpenVariantPicker, Some(pick.to_uppercase()));
    assert!(matches!(app.overlay, Overlay::None), "no popup opens");
    let cmd = rx.recv().await.unwrap();
    assert!(
        matches!(
            cmd,
            shuvarie_core::Command::SelectVariant {
                variant: Some(ref v)
            } if v == &pick
        ),
        "the canonical casing is sent"
    );
}

#[tokio::test]
async fn variant_command_default_argument_clears_the_variant() {
    let (mut app, mut rx) = app_with_rx(connected_variant());
    active_session(&mut app);
    app.run_command(CommandAction::OpenVariantPicker, Some("Default".into()));
    let cmd = rx.recv().await.unwrap();
    assert!(matches!(
        cmd,
        shuvarie_core::Command::SelectVariant { variant: None }
    ));
}

#[test]
fn variant_command_with_an_invalid_argument_shows_an_error() {
    let variants = catalog_model_variants("ollama-cloud", "glm-5.3-flash");
    let (mut app, mut rx) = app_with_rx(connected_variant());
    active_session(&mut app);
    app.run_command(CommandAction::OpenVariantPicker, Some("bogus".into()));
    assert!(app.session.error.is_some(), "an error is shown");
    let error = app.session.error.unwrap();
    let accepted = format!(
        "available: {}, {}",
        variant::DEFAULT_VARIANT,
        variants.join(", ")
    );
    assert!(
        error.contains("unknown variant `bogus`") && error.contains(&accepted),
        "the error names the accepted values: {error}"
    );
    assert!(
        rx.try_recv().is_err(),
        "nothing is sent for an invalid pick"
    );
}

#[test]
fn variant_command_without_argument_opens_the_selector() {
    let variants = catalog_model_variants("ollama-cloud", "glm-5.3-flash");
    let current = variants
        .last()
        .expect("the fixture model must declare variants")
        .clone();
    let (mut app, mut rx) = app_with_rx(connected_variant());
    active_session(&mut app);
    app.ctx.connections.active.as_mut().unwrap().variant = Some(current.clone());
    app.run_command(CommandAction::OpenVariantPicker, None);
    assert!(matches!(app.overlay, Overlay::Variant));
    assert!(app.variant_picker.open);
    // Row 0 is the unset default, then the declared variants in order.
    let preselected = 1 + variants
        .iter()
        .position(|v| v == &current)
        .expect("the current pick must be a declared variant");
    assert_eq!(
        app.variant_picker.selected, preselected,
        "the current pick is preselected"
    );
    assert!(rx.try_recv().is_err(), "no command until Enter");
}

#[test]
fn variant_command_on_a_model_without_variants_shows_an_error() {
    let mut connections = connected();
    let model = catalog_model_without_variants("anthropic");
    connections.active.as_mut().unwrap().model = Some(model.clone());
    let (mut app, mut rx) = app_with_rx(connections);
    active_session(&mut app);
    app.run_command(CommandAction::OpenVariantPicker, None);
    assert!(matches!(app.overlay, Overlay::None), "no popup opens");
    assert_eq!(
        app.session.error,
        Some(format!("model {model} has no variants"))
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn variant_command_without_a_model_shows_an_error() {
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.welcome.close();
    app.overlay = Overlay::None;
    app.run_command(CommandAction::OpenVariantPicker, Some("high".into()));
    assert_eq!(app.session.error.as_deref(), Some("no active model"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn the_variant_overlay_captures_keys_and_select_sends_the_pick() {
    let (mut app, mut rx) = app_with_rx(connected_variant());
    active_session(&mut app);
    app.run_command(CommandAction::OpenVariantPicker, None);
    let down = termina::event::KeyEvent::new(
        termina::event::KeyCode::Down,
        termina::event::Modifiers::empty(),
    );
    let enter = termina::event::KeyEvent::new(
        termina::event::KeyCode::Enter,
        termina::event::Modifiers::empty(),
    );
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(down))),
        Some(AppMessage::Variant(variant::VariantMessage::Next))
    ));
    app.update(AppMessage::Variant(variant::VariantMessage::Next));
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(enter))),
        Some(AppMessage::Variant(variant::VariantMessage::Select))
    ));
    app.update(AppMessage::Variant(variant::VariantMessage::Select));
    assert!(matches!(app.overlay, Overlay::None), "the picker closes");
    let cmd = rx.try_recv().unwrap();
    assert!(matches!(
        cmd,
        shuvarie_core::Command::SelectVariant {
            variant: Some(ref v)
        } if v == "low"
    ));
}

#[test]
fn theme_picker_opens_previews_and_restores_on_cancel() {
    let _guard = theme::lock_for_tests();
    let mut app = app_with(Connections::default());
    app.welcome.close();
    let original = theme::current();
    let _restore = PaletteRestore(original);
    // Seed cached sidebar lines so the repaint below is observable.
    app.update(AppMessage::Session(SessionMessage::Sidebar(
        SidebarMessage::SetTodos { done: 1, total: 2 },
    )));
    app.run_command(CommandAction::OpenThemePicker, None);
    assert!(matches!(app.overlay, Overlay::ThemePicker));
    assert!(app.theme_picker.open, "preselected the current theme");
    assert!(app.theme_backup.is_some(), "the palette snapshot is kept");
    let before = fg_bgs(&app);

    // Walking previews the highlighted palette live — both the global
    // palette and the sidebar's cached lines (which only rebuild on
    // messages) flip. Two rows down skips the default row and Faerun's own
    // dark row — the same Faerun-dark palette — and lands on the light one.
    app.update(AppMessage::Theme(ThemePickerMessage::Next));
    app.update(AppMessage::Theme(ThemePickerMessage::Next));
    assert_ne!(app.theme_backup, Some(theme::current()), "preview repaints");
    assert_ne!(fg_bgs(&app), before, "the sidebar repaints during preview");

    // …and closing without a selection restores the palette at open.
    app.update(AppMessage::Theme(ThemePickerMessage::Close));
    assert!(matches!(app.overlay, Overlay::None), "the overlay closes");
    assert_eq!(theme::current(), original);
    assert_eq!(fg_bgs(&app), before, "the sidebar cache is restored");
}

#[tokio::test]
async fn theme_picker_select_persists_the_choice() {
    let _guard = theme::lock_for_tests();
    let original = theme::current();
    let _restore = PaletteRestore(original);
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.welcome.close();
    app.run_command(CommandAction::OpenThemePicker, None);
    assert!(app.theme_picker.open);
    app.update(AppMessage::Theme(ThemePickerMessage::Next));
    app.update(AppMessage::Theme(ThemePickerMessage::Next));
    let previewed = theme::current();
    app.update(AppMessage::Theme(ThemePickerMessage::Select));
    assert!(matches!(app.overlay, Overlay::None), "the picker closes");
    assert!(
        app.theme_backup.is_none(),
        "the snapshot is dropped: keep the preview"
    );
    assert_eq!(theme::current(), previewed, "the previewed palette stays");
    assert_eq!(app.current_theme_pref.as_deref(), Some("Faerun:light"));
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SetUiTheme {
            pref: Some(ref pref)
        } if pref == "Faerun:light"
    ));
}

#[tokio::test]
async fn theme_command_with_an_argument_applies_directly() {
    let _guard = theme::lock_for_tests();
    let original = theme::current();
    let _restore = PaletteRestore(original);
    let (mut app, mut rx) = app_with_rx(Connections::default());
    let expected = app
        .theme_choices
        .iter()
        .find(|choice| choice.pref.as_deref() == Some("Kanagawa:lotus"))
        .expect("the built-in choice")
        .colors;
    app.welcome.close();
    app.overlay = Overlay::None;
    app.run_command(
        CommandAction::OpenThemePicker,
        Some("Kanagawa:lotus".into()),
    );
    assert!(matches!(app.overlay, Overlay::None), "no overlay opens");
    assert_eq!(theme::current(), expected);
    assert_eq!(app.current_theme_pref.as_deref(), Some("Kanagawa:lotus"));
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SetUiTheme {
            pref: Some(ref pref)
        } if pref == "Kanagawa:lotus"
    ));
}

#[tokio::test]
async fn theme_command_default_clears_the_pref() {
    let _guard = theme::lock_for_tests();
    let original = theme::current();
    let _restore = PaletteRestore(original);
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.welcome.close();
    app.overlay = Overlay::None;
    app.run_command(CommandAction::OpenThemePicker, Some("default".into()));
    assert!(matches!(app.overlay, Overlay::None));
    assert_eq!(app.current_theme_pref, None);
    assert!(matches!(
        rx.try_recv().unwrap(),
        shuvarie_core::Command::SetUiTheme { pref: None }
    ));
}

#[test]
fn theme_command_with_an_unknown_argument_shows_an_error() {
    let _guard = theme::lock_for_tests();
    let original = theme::current();
    let _restore = PaletteRestore(original);
    let (mut app, mut rx) = app_with_rx(Connections::default());
    app.welcome.close();
    app.overlay = Overlay::None;
    app.run_command(CommandAction::OpenThemePicker, Some("Nord".into()));
    assert_eq!(
        app.session.error.as_deref().map(|e| e.contains("Nord")),
        Some(true),
        "the error names the unknown theme"
    );
    assert_eq!(theme::current(), original, "the palette is untouched");
    assert!(rx.try_recv().is_err(), "no command is sent");
}

#[test]
fn terminal_scheme_report_repaints_the_auto_theme_for_the_new_mode() {
    let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (12, 12, 14));
    let mut app = app_with_theme_pref(None);
    // A mode 2031 theme report from a light terminal.
    let report = TermEvent::Csi(Csi::Mode(Mode::ReportTheme(ThemeMode::Light)));
    let msg = app
        .map_event(Event::Terminal(report))
        .expect("the report maps to a message");
    let effect = app.update(msg);
    assert!(
        matches!(effect.as_slice(), [AppEffect::QueryBackground]),
        "the exact background is re-queried after a mode report"
    );
    assert_eq!(
        theme::current(),
        shuvarie_core::ThemeColors::faerun_light(),
        "the unset default follows the terminal's mode"
    );
    assert_eq!(
        app.theme_choices[0].colors,
        shuvarie_core::ThemeColors::faerun_light(),
        "the picker's default row follows the mode"
    );

    // The OSC 11 answer refreshes the stored tone and needs no re-query.
    let answer = TermEvent::Osc(Osc::ChangeDynamicColors(
        DynamicColorNumber::TextBackgroundColor,
        vec![ColorOrQuery::Color(termina::style::RgbColor::new(
            248, 244, 235,
        ))],
    ));
    let msg = app.map_event(Event::Terminal(answer)).expect("mapped");
    assert!(
        app.update(msg).is_empty(),
        "a background color report sends no query of its own"
    );
    assert_eq!(theme::current(), shuvarie_core::ThemeColors::faerun_light());
}

#[test]
fn terminal_scheme_report_leaves_an_explicit_variant_alone() {
    let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (12, 12, 14));
    let mut app = app_with_theme_pref(Some("Faerun:dark"));
    let report = TermEvent::Csi(Csi::Mode(Mode::ReportTheme(ThemeMode::Light)));
    let msg = app
        .map_event(Event::Terminal(report))
        .expect("the report maps to a message");
    assert!(matches!(
        app.update(msg).as_slice(),
        [AppEffect::QueryBackground]
    ));
    assert_eq!(
        theme::current(),
        shuvarie_core::ThemeColors::faerun(),
        "an explicit variant keeps its palette"
    );
    assert_eq!(
        app.theme_choices[0].colors,
        shuvarie_core::ThemeColors::faerun_light(),
        "the auto rows still follow the terminal"
    );
}

#[test]
fn terminal_scheme_report_refreshes_an_open_theme_picker() {
    let _page = theme::TestPage::new(shuvarie_core::ThemeColors::faerun(), (12, 12, 14));
    let mut app = app_with_theme_pref(None);
    app.welcome.close();
    app.run_command(CommandAction::OpenThemePicker, None);
    assert!(app.theme_picker.open);

    let report = TermEvent::Csi(Csi::Mode(Mode::ReportTheme(ThemeMode::Light)));
    let msg = app
        .map_event(Event::Terminal(report))
        .expect("the report maps to a message");
    app.update(msg);
    assert_eq!(
        theme::current(),
        shuvarie_core::ThemeColors::faerun_light(),
        "the auto default repaints to the light palette"
    );
    assert_eq!(
        app.theme_backup,
        Some(shuvarie_core::ThemeColors::faerun_light()),
        "cancel restores the re-resolved palette"
    );
    assert_eq!(
        app.theme_picker.selected().map(|choice| choice.colors),
        Some(shuvarie_core::ThemeColors::faerun_light()),
        "the highlighted default row's swatch follows the mode"
    );

    // Walking previews a row from the refreshed list, and cancel restores
    // the re-resolved palette.
    app.update(AppMessage::Theme(ThemePickerMessage::Next));
    app.update(AppMessage::Theme(ThemePickerMessage::Close));
    assert_eq!(theme::current(), shuvarie_core::ThemeColors::faerun_light());
}

struct PaletteRestore(shuvarie_core::ThemeColors);

impl Drop for PaletteRestore {
    fn drop(&mut self) {
        theme::set(self.0);
    }
}

/// (fg, bg) of every cached sidebar span, for repaint assertions.
fn fg_bgs(app: &App) -> Vec<(Option<Color>, Option<Color>)> {
    app.session
        .sidebar
        .rendered_lines()
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| (s.style.fg, s.style.bg)))
        .collect()
}

/// An app with `count` tabs, plus each tab's command receiver in strip
/// order. The first tab is the one `App::new` builds.
fn app_with_tabs(
    count: usize,
) -> (
    App,
    Vec<tokio::sync::mpsc::Receiver<shuvarie_core::Command>>,
) {
    let (mut app, first) = app_with_rx(connected());
    // Past onboarding: keys route to the session, as they do once a provider
    // is configured and the app is running.
    app.welcome.close();
    app.overlay = Overlay::None;
    let mut receivers = vec![first];
    for i in 1..count {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let root = PathBuf::from(format!("/workspace/project-{i}"));
        app.open_tab(root.clone(), root, None, tx);
        receivers.push(rx);
    }
    (app, receivers)
}

#[test]
fn the_tab_bar_stays_hidden_until_there_is_a_second_tab() {
    let (app, _receivers) = app_with_tabs(1);
    assert!(
        !app.shows_tab_bar(),
        "one tab has nothing to choose between"
    );

    let (app, _receivers) = app_with_tabs(2);
    assert!(app.shows_tab_bar());
}

#[test]
fn switching_parks_one_screen_and_stages_the_other() {
    let (mut app, _receivers) = app_with_tabs(2);
    assert_eq!(app.tabs.len(), 2);
    assert!(
        app.tabs[0].screen.is_none(),
        "the active tab's screen is staged into `session`"
    );
    assert!(app.tabs[1].screen.is_some(), "the others stay parked");

    let second = app.tabs[1].id;
    app.switch_to_position(1);
    assert_eq!(app.active_index(), 1);
    assert!(app.tabs[1].screen.is_none(), "the staging moved over");
    assert!(app.tabs[0].screen.is_some(), "and the first is now parked");
    assert_eq!(second, app.tabs[app.active_index()].id);
}

#[test]
fn each_tab_keeps_its_own_draft_and_session() {
    let (mut app, _receivers) = app_with_tabs(2);
    app.session.session_id = Some(uuid::Uuid::now_v7());
    app.session.input.buffer.set("half-written prompt");
    let first_session = app.session.session_id;

    app.switch_to_position(1);
    assert!(
        app.session.input.is_empty(),
        "the second tab starts on a clean composer"
    );
    assert_eq!(app.session.session_id, None, "and on a fresh session");
    app.session.input.buffer.set("the other agent");

    app.switch_to_position(0);
    assert_eq!(app.session.input.buffer.value, "half-written prompt");
    assert_eq!(app.session.session_id, first_session);

    app.switch_to_position(1);
    assert_eq!(app.session.input.buffer.value, "the other agent");
    assert_eq!(app.session.session_id, None);
}

#[test]
fn cycling_wraps_around_the_strip_and_goto_lands_by_position() {
    let (mut app, _receivers) = app_with_tabs(3);
    assert_eq!(app.active_index(), 0);

    app.update(AppMessage::CycleTab { forward: true });
    assert_eq!(app.active_index(), 1);
    app.update(AppMessage::CycleTab { forward: true });
    app.update(AppMessage::CycleTab { forward: true });
    assert_eq!(app.active_index(), 0, "forward wraps back to the first");
    app.update(AppMessage::CycleTab { forward: false });
    assert_eq!(app.active_index(), 2, "backward wraps to the last");

    app.update(AppMessage::GotoTab { position: 1 });
    assert_eq!(app.active_index(), 1);
    // Out of range is a no-op rather than a panic: `Ctrl+9` on a three-tab
    // strip lands nowhere.
    app.update(AppMessage::GotoTab { position: 8 });
    assert_eq!(app.active_index(), 1);
}

#[test]
fn only_the_active_tab_receives_session_commands() {
    let (mut app, mut receivers) = app_with_tabs(2);
    app.ctx.send(shuvarie_core::Command::Ping);
    assert!(matches!(
        receivers[0].try_recv(),
        Ok(shuvarie_core::Command::Ping)
    ));
    assert!(
        receivers[1].try_recv().is_err(),
        "the background tab's core is not addressed"
    );

    app.switch_to_position(1);
    app.ctx.send(shuvarie_core::Command::Ping);
    assert!(receivers[0].try_recv().is_err());
    assert!(matches!(
        receivers[1].try_recv(),
        Ok(shuvarie_core::Command::Ping)
    ));
}

#[test]
fn a_connection_command_reaches_every_tabs_core() {
    let (mut app, mut receivers) = app_with_tabs(2);
    app.run_command(CommandAction::Reload, None);
    for (index, receiver) in receivers.iter_mut().enumerate() {
        assert!(
            matches!(receiver.try_recv(), Ok(shuvarie_core::Command::Reload)),
            "tab {index} has to reload too: the config is the user's"
        );
    }
}

#[test]
fn the_tab_keys_are_free_when_a_single_tab_is_open() {
    let (app, _receivers) = app_with_tabs(1);
    for code in [KeyCode::Left, KeyCode::Right, KeyCode::Char('2')] {
        let modifiers = if matches!(code, KeyCode::Char(_)) {
            Modifiers::CONTROL
        } else {
            Modifiers::ALT
        };
        let key = termina::event::KeyEvent::new(code, modifiers);
        assert!(
            !matches!(
                app.map_event(Event::Terminal(TermEvent::Key(key))),
                Some(AppMessage::CycleTab { .. } | AppMessage::GotoTab { .. })
            ),
            "{code:?} stays with the composer"
        );
    }
}

/// A stored session row, for the picker's list.
fn summary(title: &str) -> shuvarie_core::SessionSummary {
    shuvarie_core::SessionSummary {
        id: uuid::Uuid::now_v7(),
        title: title.to_string(),
        message_count: 1,
        updated_at_epoch_ms: 0,
        in_use: false,
    }
}

/// A core event for a tab other than the one on screen: the stream belongs
/// to the core that produced it, so it fills that tab's screen.
#[test]
fn a_background_tabs_event_lands_in_its_own_screen() {
    let (mut app, mut receivers) = app_with_tabs(2);
    assert_eq!(app.active_index(), 0);
    let id = uuid::Uuid::now_v7();
    let second = app.tabs[1].id;

    app.update(AppMessage::for_tab(
        second,
        AppMessage::SessionCreated {
            id,
            title: "second agent".into(),
            scene: None,
        },
    ));

    // The tab that reported it moved, the one on screen did not.
    let parked = app.tabs[1].screen.as_ref().expect("still parked");
    assert_eq!(parked.session_id, Some(id));
    assert_eq!(parked.session_title.as_deref(), Some("second agent"));
    assert_eq!(app.session.session_id, None);
    assert_eq!(app.active_index(), 0, "the user stays where they were");
    // A background tab's session row is not the picker's active one.
    assert_eq!(app.session_picker.active_id, None);

    // ...and the working slots are handed back exactly as they were: the
    // next session command still goes to the tab on screen.
    app.ctx.send(shuvarie_core::Command::Ping);
    assert!(matches!(
        receivers[0].try_recv(),
        Ok(shuvarie_core::Command::Ping)
    ));
    assert!(receivers[1].try_recv().is_err());
}

/// The same event for the tab on screen takes the direct path and never
/// stages anything.
#[test]
fn the_active_tabs_event_applies_in_place() {
    let (mut app, _receivers) = app_with_tabs(2);
    let id = uuid::Uuid::now_v7();
    let first = app.tabs[0].id;

    app.update(AppMessage::for_tab(
        first,
        AppMessage::SessionCreated {
            id,
            title: "first agent".into(),
            scene: None,
        },
    ));

    assert_eq!(app.session.session_id, Some(id));
    assert!(app.tabs[0].screen.is_none(), "nothing was parked");
    assert!(app.staged_tab.is_none(), "no tab was staged");
}

/// A turn in flight for a tab the user has since closed is dropped, not an
/// error and not a panic.
#[test]
fn an_event_for_a_closed_tab_is_dropped() {
    let (mut app, _receivers) = app_with_tabs(1);
    let before = app.session.session_id;
    app.update(AppMessage::for_tab(
        TabId::new(99),
        AppMessage::SessionCreated {
            id: uuid::Uuid::now_v7(),
            title: "gone".into(),
            scene: None,
        },
    ));
    assert_eq!(app.session.session_id, before);
    assert!(app.staged_tab.is_none());
}

/// Which events carry a tab and which are the user's own setup. Session
/// traffic is tagged; the catalog, the saved config, and an OAuth login are
/// the same in every tab and stay app-wide.
#[test]
fn core_events_are_tagged_by_tab_unless_they_are_the_users_setup() {
    let (app, _receivers) = app_with_tabs(2);
    let second = app.tabs[1].id;

    let scoped = app.map_event(Event::Core {
        tab: second,
        event: CoreEvent::TokenReceived {
            content: "hi".into(),
        },
    });
    match scoped {
        Some(AppMessage::Tab { tab, msg }) => {
            assert_eq!(tab, second);
            assert!(matches!(*msg, AppMessage::Session(_)));
        }
        _ => panic!("a stream event belongs to its tab"),
    }

    let global = app.map_event(Event::Core {
        tab: second,
        event: CoreEvent::ConfigSaved,
    });
    assert!(
        matches!(global, Some(AppMessage::ConfigSaved)),
        "the saved config is not one tab's"
    );
}

/// A new session in a background tab starts under *that* tab's default scene,
/// which is the one its own config chain declares.
#[test]
fn a_background_tabs_scene_default_is_its_own() {
    let (mut app, _receivers) = app_with_tabs(2);
    let second = app.tabs[1].id;
    let scene = |name: &str| shuvarie_core::scenes::SceneListEntry {
        id: Some(name.into()),
        name: name.into(),
        description: None,
        switchable: true,
    };
    app.update(AppMessage::for_tab(
        second,
        AppMessage::ScenesLoaded {
            scenes: vec![scene("Beta")],
            default: Some("Beta".into()),
            warnings: Vec::new(),
        },
    ));
    assert_eq!(app.scene_entries.len(), 0, "the active tab kept its own");
    assert_eq!(app.tabs[1].scenes.len(), 1);

    let msg = app.map_event(Event::Core {
        tab: second,
        event: CoreEvent::SessionStarted,
    });
    assert!(
        matches!(msg, Some(AppMessage::Tab { msg, .. })
            if matches!(*msg, AppMessage::SceneChanged { ref name } if name.as_deref() == Some("Beta"))),
        "the reporting tab's default, not the one on screen"
    );
}

/// `ScenesLoaded` for the tab on screen does reach the switcher, so a
/// single-tab run and a switch back behave as they always did.
#[test]
fn the_active_tabs_scene_set_fills_the_switcher() {
    let (mut app, _receivers) = app_with_tabs(2);
    let first = app.tabs[0].id;
    app.update(AppMessage::for_tab(
        first,
        AppMessage::ScenesLoaded {
            scenes: vec![shuvarie_core::scenes::SceneListEntry {
                id: Some("Plan".into()),
                name: "Plan".into(),
                description: None,
                switchable: true,
            }],
            default: None,
            warnings: Vec::new(),
        },
    ));
    assert_eq!(app.scene_entries.len(), 1);
    app.switch_to_position(1);
    assert!(app.scene_entries.is_empty(), "the other tab has its own");
    app.switch_to_position(0);
    assert_eq!(app.scene_entries.len(), 1, "and gets it back on return");
}

/// The picker and the tree list one store, so a background tab's answer is
/// dropped rather than drawn over another tab's session.
#[test]
fn interactive_answers_from_a_background_tab_are_ignored() {
    let (mut app, _receivers) = app_with_tabs(2);
    let second = app.tabs[1].id;

    app.update(AppMessage::for_tab(
        second,
        AppMessage::SessionsLoaded {
            sessions: vec![summary("theirs")],
        },
    ));
    assert!(app.session_picker.sessions.is_empty());
    assert!(!app.tree_popup.open);
}

/// The effect `/newtab` leaves for the render loop: the loop owns the
/// spawner, so the App can only ask.
fn new_tab_effect(args: Option<&str>) -> Option<AppEffect> {
    let (mut app, _receivers) = app_with_tabs(1);
    app.run_command(CommandAction::NewTab, args.map(str::to_string))
}

#[test]
fn newtab_without_a_path_inherits_the_active_tabs_workspace() {
    let mut app = app_with(connected());
    app.welcome.close();
    app.overlay = Overlay::None;
    let effect = app.run_command(CommandAction::NewTab, None);
    assert!(
        matches!(
            effect.as_slice(),
            [AppEffect::SpawnTab {
                path: None,
                worktree: None
            }]
        ),
        "no path means the tab I am looking at, not the process"
    );
    // The loop resolves it with `active_root`, which is the strip's tab.
    assert_eq!(app.active_root(), app.tabs[0].root);
}

#[test]
fn newtab_with_a_path_carries_it() {
    let effect = new_tab_effect(Some("/somewhere/else"));
    assert!(
        matches!(&effect, Some(AppEffect::SpawnTab { path: Some(path), worktree: None })
            if path == &PathBuf::from("/somewhere/else")),
        "got {effect:?}"
    );
}

#[test]
fn newtab_expands_a_leading_tilde() {
    let Some(home) = dirs::home_dir() else {
        return; // no home to expand against
    };
    let app = app_with(connected());
    assert_eq!(app.tab_path("~"), home);
    assert_eq!(app.tab_path("~/projects/x"), home.join("projects/x"));
    // Only a *leading* tilde expands; the rest is an ordinary path.
    assert_eq!(app.tab_path("/a/~/b"), PathBuf::from("/a/~/b"));
}

#[test]
fn closing_the_last_tab_is_refused() {
    let (mut app, _receivers) = app_with_tabs(1);
    let effect = app.run_command(CommandAction::CloseTab, None);
    assert!(
        effect.is_none(),
        "there is no core to stop and nothing to draw afterwards"
    );
    assert_eq!(app.tabs.len(), 1, "the strip is untouched");
    assert!(
        app.session
            .error
            .as_deref()
            .is_some_and(|e| e.contains("/quit")),
        "the error says what to do instead: {:?}",
        app.session.error
    );
}

#[test]
fn closing_a_tab_asks_the_loop_to_stop_the_tab_on_screen() {
    let (mut app, _receivers) = app_with_tabs(2);
    app.update(AppMessage::GotoTab { position: 1 });
    let closing = app.tabs[1].id;

    let effect = app.run_command(CommandAction::CloseTab, None);
    assert!(
        matches!(effect.as_slice(), [AppEffect::CloseTab { id }] if *id == closing),
        "the loop is told which core to stop"
    );
    // The strip is untouched until the loop answers with `TabClosed`: the
    // App cannot hand the screen over while its own sender for the closing
    // tab is still live, and that is the loop's report to make.
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(
        app.active_index(),
        1,
        "the tab stays on screen until its core is stopped"
    );
}

#[test]
fn a_tab_opened_by_the_loop_is_shown_and_offered_to_it() {
    let (mut app, _receivers) = app_with_tabs(1);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.update(AppMessage::TabOpened {
        root: PathBuf::from("/elsewhere/project"),
        project_root: PathBuf::from("/elsewhere/project"),
        worktree: None,
        cmd_tx: tx,
    });

    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active_index(), 1, "a new tab is the one you see");
    let id = app.take_opened_tab().expect("the loop registers the core");
    assert_eq!(id, app.tabs[1].id);
    assert!(app.take_opened_tab().is_none(), "the outbox drains once");
    // The invariants that make the staging work.
    assert!(app.tabs[1].screen.is_none(), "the new tab is staged");
    assert!(app.tabs[0].screen.is_some(), "the old one is parked");
    assert_eq!(
        app.tabs[1].root,
        PathBuf::from("/elsewhere/project"),
        "the tab carries the workspace its core was spawned for"
    );
}

#[test]
fn a_tab_that_will_not_open_explains_itself_and_adds_nothing() {
    let (mut app, _receivers) = app_with_tabs(1);
    app.update(AppMessage::TabOpenFailed {
        root: PathBuf::from("/nope"),
        error: "/nope: No such file or directory".into(),
    });
    assert_eq!(app.tabs.len(), 1);
    let error = app.session.error.as_deref().expect("the user is told why");
    assert!(error.contains("/nope"), "{error}");
    assert!(app.take_opened_tab().is_none());
}

#[test]
fn closing_the_active_tab_hands_the_screen_to_a_neighbour() {
    let (mut app, _receivers) = app_with_tabs(3);
    app.update(AppMessage::GotoTab { position: 0 });
    let closing = app.tabs[0].id;
    app.session
        .input
        .buffer
        .set("draft that goes away with the tab");

    app.update(AppMessage::TabClosed { id: closing });

    assert_eq!(app.tabs.len(), 2);
    assert!(!app.tabs.iter().any(|tab| tab.id == closing));
    assert_eq!(app.active_index(), 0, "the next tab took the position");
    assert!(app.tabs[0].screen.is_none(), "and is the one staged");
    assert!(app.tabs[1].screen.is_some());
    assert!(
        app.session.input.is_empty(),
        "the closed tab's draft did not follow it"
    );
    // The closed tab's sender went with it: the remaining tab's core is the
    // one the app now addresses.
    assert!(app.ctx.cmd_tx.same_channel(&app.tabs[0].cmd_tx));
}

#[test]
fn closing_a_background_tab_leaves_the_screen_alone() {
    let (mut app, _receivers) = app_with_tabs(3);
    app.update(AppMessage::GotoTab { position: 1 });
    app.session.input.buffer.set("still typing here");
    let staged = app.tabs[1].id;
    let closing = app.tabs[2].id;

    app.update(AppMessage::TabClosed { id: closing });

    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.tabs[1].id, staged, "the visible tab did not move");
    assert!(app.tabs[1].screen.is_none(), "the same tab is still staged");
    assert_eq!(app.session.input.buffer.value, "still typing here");
}

#[test]
fn the_tab_commands_parse_and_closetab_takes_no_arguments() {
    use super::super::commands::{CommandRef, parse_command};

    let parsed = parse_command("/newtab /tmp/x").expect("newtab takes a path");
    assert_eq!(parsed.action, CommandAction::NewTab);
    assert_eq!(parsed.args.as_deref(), Some("/tmp/x"));
    assert_eq!(
        parse_command("/newtab").map(|p| p.action),
        Some(CommandAction::NewTab)
    );

    assert_eq!(
        parse_command("/closetab").map(|p| p.action),
        Some(CommandAction::CloseTab)
    );
    assert!(
        parse_command("/closetab extra").is_none(),
        "closing the tab you name is not a thing; the active one closes"
    );

    // The aliases the menus show.
    assert_eq!(
        CommandRef::Builtin(CommandAction::NewTab).slash_alias(),
        "newtab"
    );
    assert_eq!(
        CommandRef::Builtin(CommandAction::CloseTab).slash_alias(),
        "closetab"
    );
}

/// A temp git repository with one committed file, for the `/worktree` tests.
fn worktree_repo(name: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix(&format!("shuvarie-app-{name}-"))
        .tempdir()
        .unwrap();
    let path = dir.path();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "shuvarie"]);
    run(&["config", "user.email", "shuvarie@example.invalid"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(path.join("a.txt"), "one\n").unwrap();
    run(&["add", "--all"]);
    run(&["commit", "-qm", "init"]);
    dir
}

#[test]
fn worktree_command_parses_its_subcommands() {
    use super::super::commands::parse_command;

    for (text, args) in [
        ("/worktree", None),
        ("/worktree status", Some("status")),
        ("/worktree apply", Some("apply")),
        ("/worktree topic", Some("topic")),
    ] {
        let parsed = parse_command(text).unwrap_or_else(|| panic!("{text} should parse"));
        assert_eq!(parsed.action, CommandAction::Worktree, "{text}");
        assert_eq!(parsed.args.as_deref(), args, "{text}");
    }
}

#[test]
fn worktree_named_opens_a_tab_in_that_worktree() {
    let mut app = app_with(connected());
    app.welcome.close();
    app.overlay = Overlay::None;
    let effect = app.run_command(CommandAction::Worktree, Some("topic".into()));
    assert!(
        matches!(
            &effect,
            Some(AppEffect::SpawnTab {
                path: None,
                worktree: Some(name)
            }) if name == "topic"
        ),
        "got {effect:?}"
    );
}

#[test]
fn worktree_with_an_invalid_name_is_refused() {
    let (mut app, _receivers) = app_with_tabs(1);
    let effect = app.run_command(CommandAction::Worktree, Some("--bad".into()));
    assert!(effect.is_none());
    assert!(
        app.session
            .error
            .as_deref()
            .is_some_and(|e| e.contains("invalid worktree name")),
        "{:?}",
        app.session.error
    );
}

#[test]
fn bare_worktree_command_reports_the_active_tabs_worktree() {
    let (mut app, _receivers) = app_with_tabs(1);
    app.tabs[0].root = PathBuf::from("/repo");
    app.tabs[0].project_root = PathBuf::from("/repo");
    app.tabs[0].worktree = None;
    app.run_command(CommandAction::Worktree, None);
    let status = app.session.status.clone().unwrap_or_default();
    assert!(status.contains("main worktree"), "{status}");

    app.tabs[0].root = PathBuf::from("/repo/.git/shuvarie/worktrees/topic");
    app.tabs[0].worktree = Some("topic".into());
    app.run_command(CommandAction::Worktree, Some("status".into()));
    let status = app.session.status.clone().unwrap_or_default();
    assert!(status.contains("worktree topic"), "{status}");
    assert!(status.contains("project /repo"), "{status}");
}

#[test]
fn worktree_apply_in_the_main_worktree_is_refused() {
    let (mut app, _receivers) = app_with_tabs(1);
    app.tabs[0].worktree = None;
    app.run_command(CommandAction::Worktree, Some("apply".into()));
    assert!(
        app.session
            .error
            .as_deref()
            .is_some_and(|e| e.contains("main worktree")),
        "{:?}",
        app.session.error
    );
}

#[test]
fn worktree_apply_command_applies_the_worktrees_changes_to_main() {
    let repo = worktree_repo("apply");
    let project = repo.path().canonicalize().unwrap();
    let checkout = shuvarie_core::worktree::ensure(&project, "topic").unwrap();
    std::fs::write(checkout.agent_root.join("a.txt"), "edited\n").unwrap();

    let (mut app, _receivers) = app_with_tabs(1);
    app.tabs[0].root = checkout.agent_root.clone();
    app.tabs[0].project_root = project.clone();
    app.tabs[0].worktree = Some("topic".into());
    let effect = app.run_command(CommandAction::Worktree, Some("apply".into()));
    assert!(effect.is_none());
    assert_eq!(
        std::fs::read_to_string(project.join("a.txt")).unwrap(),
        "edited\n"
    );
    let status = app.session.status.clone().unwrap_or_default();
    assert!(status.contains("applied worktree topic"), "{status}");

    // A second apply finds nothing new.
    app.run_command(CommandAction::Worktree, Some("apply".into()));
    let status = app.session.status.clone().unwrap_or_default();
    assert!(status.contains("no changes to apply"), "{status}");
}

#[test]
fn alt_arrows_cycle_and_ctrl_digits_jump() {
    let (app, _receivers) = app_with_tabs(3);
    let alt = |code| {
        Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
            code,
            Modifiers::ALT,
        )))
    };
    let ctrl = |code| {
        Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
            code,
            Modifiers::CONTROL,
        )))
    };

    assert!(matches!(
        app.map_event(alt(KeyCode::Right)),
        Some(AppMessage::CycleTab { forward: true })
    ));
    assert!(matches!(
        app.map_event(alt(KeyCode::Left)),
        Some(AppMessage::CycleTab { forward: false })
    ));
    assert!(matches!(
        app.map_event(ctrl(KeyCode::Char('3'))),
        Some(AppMessage::GotoTab { position: 2 })
    ));
    // A digit with no tab behind it still maps; the update is what ignores
    // it, so the key never falls through to the composer and gets typed.
    assert!(matches!(
        app.map_event(ctrl(KeyCode::Char('9'))),
        Some(AppMessage::GotoTab { position: 8 })
    ));
    // `Alt+<digit>` no longer jumps: that chord belongs to the composer.
    assert!(
        !matches!(
            app.map_event(alt(KeyCode::Char('3'))),
            Some(AppMessage::GotoTab { .. })
        ),
        "Alt+digit is not a tab key"
    );
    // The plain digit is text.
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(
            termina::event::KeyEvent::new(KeyCode::Char('2'), Modifiers::NONE)
        ))),
        Some(AppMessage::Session(SessionMessage::Text(_)))
    ));
}

#[test]
fn configured_keys_rebind_app_actions() {
    let (mut app, _receivers) = app_with_rx(connected());
    active_session(&mut app);
    let mut keys = KeysConfig::default();
    keys.set(
        KeyAction::CommandMenu,
        vec![shuvarie_core::KeyChord::parse("Ctrl+K").unwrap()],
    );
    keys.set(
        KeyAction::Quit,
        vec![shuvarie_core::KeyChord::parse("Ctrl+Q").unwrap()],
    );
    app.apply_keys(&keys);

    let ctrl = |c| {
        Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
            KeyCode::Char(c),
            Modifiers::CONTROL,
        )))
    };
    assert!(matches!(
        app.map_event(ctrl('k')),
        Some(AppMessage::OpenCommandMenu)
    ));
    assert!(!matches!(
        app.map_event(ctrl('m')),
        Some(AppMessage::OpenCommandMenu)
    ));
    assert!(matches!(
        app.map_event(ctrl('q')),
        Some(AppMessage::RequestQuit)
    ));
    // With the quit action moved, Ctrl+C no longer quits on an empty
    // composer, but it still clears a draft through `clear-input`.
    assert!(!matches!(
        app.map_event(ctrl('c')),
        Some(AppMessage::RequestQuit)
    ));
    app.session.input.buffer.set("draft");
    assert!(matches!(
        app.map_event(ctrl('c')),
        Some(AppMessage::Session(SessionMessage::Text(
            TextAreaMessage::Clear
        )))
    ));
}

#[test]
fn configured_keys_rebind_tab_chords() {
    let (mut app, _receivers) = app_with_tabs(3);
    let mut keys = KeysConfig::default();
    keys.set(
        KeyAction::TabNext,
        vec![shuvarie_core::KeyChord::parse("Alt+L").unwrap()],
    );
    keys.set(
        KeyAction::Tab2,
        vec![shuvarie_core::KeyChord::parse("F2").unwrap()],
    );
    app.apply_keys(&keys);

    let alt = |code| {
        Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
            code,
            Modifiers::ALT,
        )))
    };
    assert!(matches!(
        app.map_event(alt(KeyCode::Char('l'))),
        Some(AppMessage::CycleTab { forward: true })
    ));
    assert!(!matches!(
        app.map_event(alt(KeyCode::Right)),
        Some(AppMessage::CycleTab { .. })
    ));
    assert!(matches!(
        app.map_event(Event::Terminal(TermEvent::Key(
            termina::event::KeyEvent::new(KeyCode::Function(2), Modifiers::NONE)
        ))),
        Some(AppMessage::GotoTab { position: 1 })
    ));
}

/// One row of a configured scene set; `None` is the built-in Default.
fn scene_entry(id: Option<&str>, switchable: bool) -> shuvarie_core::scenes::SceneListEntry {
    let name = id.unwrap_or(shuvarie_core::scenes::DEFAULT_SCENE_NAME);
    shuvarie_core::scenes::SceneListEntry {
        id: id.map(str::to_string),
        name: name.to_string(),
        description: None,
        switchable,
    }
}

fn ctrl_alt_key(code: KeyCode) -> Event {
    Event::Terminal(TermEvent::Key(termina::event::KeyEvent::new(
        code,
        Modifiers::CONTROL | Modifiers::ALT,
    )))
}

/// `Ctrl+Alt+←/→` walks the configured set, wrapping at either end, and
/// asks the core to switch (the core, not the app, is the authority).
#[test]
fn ctrl_alt_arrows_cycle_scenes_and_wrap() {
    let (mut app, mut rx) = app_with_rx(connected());
    app.welcome.close();
    app.overlay = Overlay::None;
    app.update(AppMessage::ScenesLoaded {
        scenes: vec![
            scene_entry(None, true),
            scene_entry(Some("Plan"), true),
            scene_entry(Some("Review"), true),
        ],
        default: None,
        warnings: Vec::new(),
    });
    assert_eq!(app.current_scene, None, "the built-in scene is current");

    // Route a chord the way the render loop does, then report the scene it
    // asked for (`None` = the built-in Default).
    let mut cycle = |app: &mut App, code| {
        let msg = app.map_event(ctrl_alt_key(code)).expect("the chord maps");
        app.update(msg);
        match rx.try_recv().expect("a switch is sent") {
            shuvarie_core::Command::SwitchScene { name } => name,
            other => panic!("unexpected command: {other:?}"),
        }
    };

    assert_eq!(cycle(&mut app, KeyCode::Right).as_deref(), Some("Plan"));
    // Backward from the built-in scene wraps to the last one.
    assert_eq!(cycle(&mut app, KeyCode::Left).as_deref(), Some("Review"));

    // Forward from the last one wraps to the built-in Default, which the
    // core names with `None`.
    app.set_scene(Some("Review".into()));
    assert_eq!(cycle(&mut app, KeyCode::Right), None);
    app.set_scene(Some("Plan".into()));
    assert_eq!(cycle(&mut app, KeyCode::Left), None);

    // A set with one scene has nowhere to go, and the key is not typed.
    app.update(AppMessage::ScenesLoaded {
        scenes: vec![scene_entry(Some("Plan"), true)],
        default: None,
        warnings: Vec::new(),
    });
    assert!(matches!(
        app.map_event(ctrl_alt_key(KeyCode::Right)),
        Some(AppMessage::CycleScene { forward: true })
    ));
    let msg = app
        .map_event(ctrl_alt_key(KeyCode::Right))
        .expect("the chord maps");
    app.update(msg);
    assert!(rx.try_recv().is_err(), "no scene is asked for");
}

/// The cycle steps over a scene that cannot be entered anymore: an
/// interlude-less scene in a session that already has messages.
#[test]
fn a_mid_session_cycle_skips_start_only_scenes() {
    let (mut app, mut rx) = app_with_rx(connected());
    app.welcome.close();
    app.overlay = Overlay::None;
    app.update(AppMessage::ScenesLoaded {
        scenes: vec![
            scene_entry(None, true),
            scene_entry(Some("Draft"), false),
            scene_entry(Some("Review"), true),
        ],
        default: None,
        warnings: Vec::new(),
    });
    assert!(
        !app.session.has_messages(),
        "a fresh session may enter any scene"
    );
    app.session.update(SessionMessage::TurnStarted {
        content: "hello".into(),
        attachments: Vec::new(),
        steered: false,
    });

    let msg = app
        .map_event(ctrl_alt_key(KeyCode::Right))
        .expect("the chord maps");
    app.update(msg);
    match rx.try_recv().expect("a switch is sent") {
        shuvarie_core::Command::SwitchScene { name } => {
            assert_eq!(name.as_deref(), Some("Review"), "Draft is stepped over");
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn btw_command_sends_the_side_question_and_bare_btw_explains_usage() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    let main_tab = app.tabs[0].id;

    app.run_command(CommandAction::Btw, Some("  why is this failing?  ".into()));
    let commands = take_commands(&mut rx);
    let sent: Vec<(u64, String)> = commands
        .iter()
        .filter_map(|cmd| match cmd {
            shuvarie_core::Command::SideQuestion { id, question } => Some((*id, question.clone())),
            _ => None,
        })
        .collect();
    assert!(
        sent == vec![(0, "why is this failing?".to_string())],
        "{commands:?}"
    );
    assert_eq!(app.tabs.len(), 2, "the side question opens in a new tab");
    let side_tab = app.tabs[1].id;
    assert_eq!(app.active, side_tab, "and the new tab is focused");
    assert_eq!(
        app.tabs[1].kind,
        TabKind::SideQuestion {
            id: 0,
            parent: main_tab,
            label: "btw: why is this failing?".into(),
        }
    );
    assert!(app.session.is_side_question_tab());
    assert!(
        app.tabs[1].cmd_tx.same_channel(&app.tabs[0].cmd_tx),
        "the side tab shares its parent's core"
    );

    app.run_command(CommandAction::Btw, None);
    assert!(take_commands(&mut rx).is_empty(), "no question, no command");
    assert_eq!(app.session.error.as_deref(), Some("usage: /btw <question>"));
}

#[test]
fn goal_command_starts_the_goal_and_bare_goal_opens_the_dialog() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);

    app.run_command(
        CommandAction::Goal,
        Some("  Migrate the auth package  ".into()),
    );
    let commands = take_commands(&mut rx);
    assert!(
        matches!(
            commands.as_slice(),
            [shuvarie_core::Command::SetGoal { objective }]
                if objective == "Migrate the auth package"
        ),
        "the objective is trimmed and sent as SetGoal: {commands:?}"
    );
    assert_eq!(app.tabs.len(), 1, "a goal stays in the conversation's tab");

    // Bare `/goal` opens the dialog on the conversation's goals instead of
    // sending anything: with none yet it says so, and with a goal reported it
    // lists it.
    app.run_command(CommandAction::Goal, None);
    assert!(
        take_commands(&mut rx).is_empty(),
        "no objective, no command"
    );
    assert!(matches!(app.overlay, Overlay::Goal));
    assert!(app.goal_popup.open, "the dialog opened");

    let goals = vec![shuvarie_core::Goal {
        id: 1,
        objective: "Make the build green".into(),
        status: shuvarie_core::GoalStatus::Active,
        summary: None,
        continuations: 2,
        started_ms: 0,
    }];
    app.session.update(SessionMessage::SetGoals {
        goals: goals.clone(),
    });
    app.run_command(CommandAction::Goal, None);
    assert!(app.goal_popup.open);

    // Escape closes the dialog and hands the keyboard back to the session.
    let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(key)))
        .expect("the overlay captures the key");
    assert!(matches!(msg, AppMessage::Goal(GoalMessage::Close)));
    app.update(msg);
    assert!(matches!(app.overlay, Overlay::None));
    assert!(!app.goal_popup.open);
}

#[test]
fn goal_changed_events_update_the_tab_that_owns_the_conversation() {
    let (mut app, _receivers) = app_with_tabs(2);
    let second = app.tabs[1].id;
    let goals = vec![shuvarie_core::Goal {
        id: 1,
        objective: "Make the build green".into(),
        status: shuvarie_core::GoalStatus::Active,
        summary: None,
        continuations: 0,
        started_ms: 0,
    }];
    let msg = app
        .map_event(Event::Core {
            tab: second,
            event: CoreEvent::GoalChanged {
                goals: goals.clone(),
            },
        })
        .expect("the goal board maps to a message");
    assert!(
        matches!(&msg, AppMessage::Tab { tab, .. } if *tab == second),
        "the goal board belongs to the tab whose core reported it"
    );
    app.update(msg);
    let second_screen = app.tabs[1].screen.as_ref().expect("the parked screen");
    assert_eq!(
        second_screen
            .active_goal()
            .map(|goal| goal.objective.as_str()),
        Some("Make the build green"),
        "a background tab's session tracks its own goals"
    );
    assert_eq!(
        second_screen.sidebar.goals, goals,
        "and its sidebar lists them"
    );
    assert!(
        app.session.active_goal().is_none() && app.session.sidebar.goals.is_empty(),
        "the tab on screen keeps its own"
    );
}

#[test]
fn side_question_events_and_asks_are_routed_by_fork_id_to_their_own_tab() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    let main_tab = app.tabs[0].id;
    app.run_command(CommandAction::Btw, Some("side?".into()));
    let side_tab = app.tabs[1].id;
    app.update(AppMessage::GotoTab { position: 0 });
    assert_eq!(app.active, main_tab, "back on the main session");
    let _ = take_commands(&mut rx);

    // The side update arrives on the parent core's stream and lands in the
    // fork's parked tab, not the main session the user is looking at.
    let msg = app
        .map_event(Event::Core {
            tab: main_tab,
            event: CoreEvent::SideQuestion {
                id: 0,
                event: shuvarie_core::SideQuestionEvent::Token {
                    content: "side answer".into(),
                },
            },
        })
        .expect("the side event maps");
    assert!(matches!(
        &msg,
        AppMessage::Tab { tab, msg }
            if *tab == side_tab
                && matches!(**msg, AppMessage::Session(SessionMessage::SideQuestion(_)))
    ));
    app.update(msg);
    assert!(
        app.tabs[1]
            .screen
            .as_ref()
            .is_some_and(SessionScreen::side_question_open),
        "a background tab keeps its own side-question panel"
    );
    assert!(
        !app.session.side_question_open(),
        "the active tab is untouched"
    );

    // A side permission ask carries the fork id and routes the same way;
    // the main turn's own ask (side: None) stays on the main tab.
    let msg = app
        .map_event(Event::Core {
            tab: main_tab,
            event: CoreEvent::PermissionRequested {
                id: 3,
                side: Some(0),
                description: "Read `secret.txt`".into(),
                allow_session: true,
                allow_dir: false,
            },
        })
        .expect("the side ask maps");
    assert!(matches!(&msg, AppMessage::Tab { tab, .. } if *tab == side_tab));
    app.update(msg);
    assert!(app.tabs[1].screen.as_ref().unwrap().permission.open);
    assert!(!app.session.permission.open, "the main screen stays clear");

    let msg = app
        .map_event(Event::Core {
            tab: main_tab,
            event: CoreEvent::PermissionRequested {
                id: 4,
                side: None,
                description: "Run `cargo test`".into(),
                allow_session: true,
                allow_dir: false,
            },
        })
        .expect("the main ask maps");
    assert!(matches!(&msg, AppMessage::Tab { tab, .. } if *tab == main_tab));

    // An update for a fork that has no tab is dropped instead of landing
    // in the main session.
    assert!(
        app.map_event(Event::Core {
            tab: main_tab,
            event: CoreEvent::SideQuestion {
                id: 99,
                event: shuvarie_core::SideQuestionEvent::Done,
            },
        })
        .is_none()
    );
}

#[test]
fn escape_on_a_running_side_question_tab_closes_it_and_cancels_the_fork() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    let main_tab = app.tabs[0].id;
    app.run_command(CommandAction::Btw, Some("side?".into()));
    assert_eq!(app.tabs.len(), 2);
    let _ = take_commands(&mut rx);

    let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(key)))
        .expect("Escape maps");
    app.update(msg);
    assert_eq!(app.tabs.len(), 1, "the side tab closes");
    assert_eq!(app.active, main_tab, "and the main session is shown again");
    assert!(!app.session.is_side_question_tab());
    let commands = take_commands(&mut rx);
    assert!(
        commands
            .iter()
            .any(|cmd| matches!(cmd, shuvarie_core::Command::CancelSideQuestion { id: 0 })),
        "{commands:?}"
    );
    assert!(
        app.map_event(Event::Core {
            tab: main_tab,
            event: CoreEvent::SideQuestion {
                id: 0,
                event: shuvarie_core::SideQuestionEvent::Done,
            },
        })
        .is_none(),
        "late events from the closed fork are dropped"
    );
}

/// Each `/btw` gets its own tab with its own fork id, so several side
/// questions can run at once and each update lands on the right one.
#[test]
fn several_side_question_tabs_coexist_and_navigate() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    let main_tab = app.tabs[0].id;

    app.run_command(CommandAction::Btw, Some("first?".into()));
    let side1 = app.tabs[1].id;
    app.update(AppMessage::GotoTab { position: 0 });
    app.run_command(CommandAction::Btw, Some("second?".into()));
    let side2 = app.tabs[2].id;
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.tabs[1].side_question_id(), Some(0));
    assert_eq!(app.tabs[2].side_question_id(), Some(1));
    assert_eq!(app.active, side2);
    let sent: Vec<(u64, String)> = take_commands(&mut rx)
        .into_iter()
        .filter_map(|cmd| match cmd {
            shuvarie_core::Command::SideQuestion { id, question } => Some((id, question)),
            _ => None,
        })
        .collect();
    assert_eq!(
        sent,
        vec![(0, "first?".to_string()), (1, "second?".to_string())]
    );
    assert!(app.tabs.iter().all(|tab| tab.root == app.tabs[0].root));
    assert!(
        app.tabs[2].cmd_tx.same_channel(&app.tabs[0].cmd_tx),
        "both forks share the main tab's core"
    );

    // While side2 is on screen, an update for side1 routes to side1's
    // parked screen and leaves side2's fork running.
    let msg = app
        .map_event(Event::Core {
            tab: main_tab,
            event: CoreEvent::SideQuestion {
                id: 0,
                event: shuvarie_core::SideQuestionEvent::Token {
                    content: "one".into(),
                },
            },
        })
        .expect("maps");
    assert!(matches!(&msg, AppMessage::Tab { tab, .. } if *tab == side1));
    app.update(msg);
    assert!(app.tabs[1].screen.as_ref().unwrap().side_question_running());
    assert!(app.session.side_question_running());

    // Closing side1 leaves side2 and the main tab alone.
    app.update(AppMessage::GotoTab { position: 1 });
    let key = termina::event::KeyEvent::new(KeyCode::Escape, termina::event::Modifiers::NONE);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(key)))
        .expect("Escape maps");
    app.update(msg);
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.tabs[0].id, main_tab);
    assert_eq!(app.tabs[1].id, side2);
    assert_eq!(app.active, side2, "the neighbour takes the screen");
}

/// A side-question tab is read-only: the app-level command menu, search,
/// and scene chords are not reachable from it (they share the parent core).
#[test]
fn side_question_tab_keeps_the_main_session_chords_out() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    let main_tab = app.tabs[0].id;
    app.run_command(CommandAction::Btw, Some("side?".into()));
    let side_tab = app.active;
    let _ = take_commands(&mut rx);

    let ctrl_m = termina::event::KeyEvent::new(KeyCode::Char('m'), Modifiers::CONTROL);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(ctrl_m)))
        .expect("the key maps to the side panel");
    assert!(matches!(msg, AppMessage::Session(SessionMessage::Side(_))));
    app.update(msg);
    assert!(!app.command_menu.open, "no command menu on a side tab");
    assert!(matches!(app.overlay, Overlay::None));
    assert!(
        app.map_event(Event::Core {
            tab: main_tab,
            event: CoreEvent::SessionStarted,
        })
        .is_some()
    );

    // Alt+Left still navigates back to the main session tab.
    let alt_left = termina::event::KeyEvent::new(KeyCode::Left, Modifiers::ALT);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(alt_left)))
        .expect("Alt+Left maps while on a side tab");
    assert!(matches!(msg, AppMessage::CycleTab { forward: false }));
    app.update(msg);
    assert_eq!(app.active, main_tab);
    assert_ne!(app.active, side_tab);

    // And `Ctrl+<digit>` jumps by position from a side tab too.
    let ctrl_2 = termina::event::KeyEvent::new(KeyCode::Char('2'), Modifiers::CONTROL);
    let msg = app
        .map_event(Event::Terminal(TermEvent::Key(ctrl_2)))
        .expect("Ctrl+2 maps while on a side tab");
    assert!(matches!(msg, AppMessage::GotoTab { position: 1 }));
    app.update(msg);
    assert_eq!(app.active, side_tab);
}

/// Closing the main session tab while its side questions are open takes
/// them with it (they share its core), and refuses when nothing would
/// remain.
#[test]
fn closing_the_main_tab_closes_its_side_question_tabs() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.run_command(CommandAction::Btw, Some("side?".into()));
    let main_tab = app.tabs[0].id;
    app.update(AppMessage::GotoTab { position: 0 });
    assert_eq!(app.active, main_tab);
    let _ = take_commands(&mut rx);

    // Only the main tab and its side tab exist: closing would leave none.
    assert!(app.run_command(CommandAction::CloseTab, None).is_none());
    assert_eq!(app.tabs.len(), 2);
    assert!(
        app.session
            .error
            .as_deref()
            .is_some_and(|error| error.contains("last tab"))
    );

    // With another session tab around, closing the main one closes its side
    // tabs too and cancels their forks.
    let (mut app, mut receivers) = app_with_tabs(2);
    let first = app.tabs[0].id;
    let second = app.tabs[1].id;
    app.run_command(CommandAction::Btw, Some("side?".into()));
    assert_eq!(app.tabs.len(), 3);
    let side_tab = app.tabs[2].id;
    app.update(AppMessage::GotoTab { position: 0 });
    let _ = take_commands(&mut receivers[0]);
    let effect = app.run_command(CommandAction::CloseTab, None);
    assert!(matches!(effect.as_slice(), [AppEffect::CloseTab { id }] if *id == first));
    let _ = take_commands(&mut receivers[0]);
    // The loop answers `TabClosed` after stopping the core; applying it here
    // removes the main tab and its side tab together, cancelling the fork
    // through the shared core on the way out.
    app.update(AppMessage::TabClosed { id: first });
    let commands = take_commands(&mut receivers[0]);
    assert!(
        commands
            .iter()
            .any(|cmd| matches!(cmd, shuvarie_core::Command::CancelSideQuestion { id: 0 })),
        "{commands:?}"
    );
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.tabs[0].id, second);
    assert_eq!(app.active, second);
    assert!(app.tabs.iter().all(|tab| tab.id != side_tab));
}

#[test]
fn side_question_label_previews_one_line() {
    assert_eq!(
        side_question_label("  why is\nthis   failing?  "),
        "btw: why is this failing?"
    );
    let long = "a".repeat(40);
    let label = side_question_label(&long);
    assert!(label.starts_with("btw: aaaa"), "{label}");
    assert!(label.ends_with('…'), "{label}");
}

/// A background `/btw` tab that closes itself (its Escape routed through
/// `apply_to_tab`) must not leave the working slots holding a removed tab's
/// state: the active tab's screen, sender, and session come back intact.
#[test]
fn a_background_side_question_tab_closing_restores_the_active_tab() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.session.session_title = Some("main".into());
    let main_tab = app.tabs[0].id;
    app.run_command(CommandAction::Btw, Some("side?".into()));
    let side_tab = app.tabs[1].id;
    app.update(AppMessage::GotoTab { position: 0 });
    let _ = take_commands(&mut rx);
    assert_eq!(app.active, main_tab);

    let effect = app.update(AppMessage::Tab {
        tab: side_tab,
        msg: Box::new(AppMessage::Session(SessionMessage::Side(
            crate::tui::session::side_question::SideQuestionMessage::Dismiss,
        ))),
    });
    assert!(
        effect.is_empty(),
        "closing a side tab is carried out in the app loop"
    );
    assert_eq!(app.tabs.len(), 1, "the side tab is gone");
    assert_eq!(app.active, main_tab);
    assert_eq!(
        app.session.session_title.as_deref(),
        Some("main"),
        "the working slots still hold the active tab"
    );
    assert!(
        app.ctx.cmd_tx.same_channel(&app.tabs[0].cmd_tx),
        "and its core sender"
    );
    assert!(
        app.session_picker.active_id.is_none(),
        "nothing of the removed tab's staging lingers"
    );
}

/// A connection-scoped command reaches each core once even with `/btw`
/// tabs sharing a parent's core.
#[test]
fn global_commands_dedupe_shared_side_question_cores() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.run_command(CommandAction::Btw, Some("side?".into()));
    app.update(AppMessage::GotoTab { position: 0 });
    let _ = take_commands(&mut rx);
    app.run_command(CommandAction::Reload, None);
    let reloads = take_commands(&mut rx)
        .into_iter()
        .filter(|cmd| matches!(cmd, shuvarie_core::Command::Reload))
        .count();
    assert_eq!(reloads, 1, "the shared core gets one Reload, not two");
}

#[test]
fn settings_command_opens_the_overlay_and_asks_the_core_for_a_snapshot() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.run_command(CommandAction::OpenSettings, None);
    assert!(matches!(app.overlay, Overlay::Settings));
    assert!(app.settings_editor.open);
    assert!(
        take_commands(&mut rx)
            .iter()
            .any(|cmd| matches!(cmd, shuvarie_core::Command::LoadSettings)),
        "opening settings asks the active core for the layers"
    );
}

#[test]
fn settings_loaded_applies_the_ui_prefs_live() {
    let (mut app, mut rx) = app_with_rx(connected());
    active_session(&mut app);
    app.run_command(CommandAction::OpenSettings, None);
    let _ = take_commands(&mut rx);

    let mut effective = shuvarie_core::Config::default();
    effective.ui.sidebar = shuvarie_core::SidebarPref::Collapsed;
    effective.ui.copy_on_select = true;
    let snapshot = shuvarie_core::SettingsSnapshot {
        global: shuvarie_core::Config::default(),
        local: shuvarie_core::Config::default(),
        effective,
        global_path: PathBuf::from("/tmp/global.kdl"),
        local_path: PathBuf::from("/tmp/local.kdl"),
        local_writable: true,
        local_readonly_reason: None,
        explicit_config: false,
    };
    app.update(AppMessage::SettingsLoaded {
        snapshot: Box::new(snapshot),
    });
    assert_eq!(app.ui.sidebar, shuvarie_core::SidebarPref::Collapsed);
    assert!(app.ui.copy_on_select);
    assert!(
        take_commands(&mut rx).is_empty(),
        "a snapshot from opening settings does not broadcast a reload"
    );
}

#[test]
fn settings_loaded_updates_the_assisted_by_format() {
    let (mut app, _rx) = app_with_rx(connected());
    active_session(&mut app);
    app.session.models_used = vec![shuvarie_core::ModelUsage {
        code: "glm-5.3-flash".into(),
        scene: None,
    }];

    let mut effective = shuvarie_core::Config::default();
    effective.assisted_by.format = Some("{{ agent }}/{{ codes | join(\", \") }}".into());
    let snapshot = shuvarie_core::SettingsSnapshot {
        global: shuvarie_core::Config::default(),
        local: shuvarie_core::Config::default(),
        effective,
        global_path: PathBuf::from("/tmp/global.kdl"),
        local_path: PathBuf::from("/tmp/local.kdl"),
        local_writable: true,
        local_readonly_reason: None,
        explicit_config: false,
    };
    app.update(AppMessage::SettingsLoaded {
        snapshot: Box::new(snapshot),
    });

    app.run_command(CommandAction::AssistedBy, None);
    let effects = app.update(AppMessage::AssistedBy(AssistedByMessage::Copy));
    assert!(
        matches!(
            effects.as_slice(),
            [AppEffect::CopyToClipboard(content)]
                if content == "Shuvarie/glm-5.3-flash"
        ),
        "the popup renders with the configured format: {effects:?}"
    );
}
