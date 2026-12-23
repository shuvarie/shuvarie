use ratatui::prelude::*;
use ratatui::style::Modifier;
use selune::Provider;
use shuvarie_core::catalog::{RegistrySnapshot, RegistrySource, SELUNE_REGISTRY, registry_catalog};
use shuvarie_core::{CustomRegistry, RegistriesConfig, RegistryEntry};

use super::theme;

/// The display name for the built-in registry's group.
const SELUNE_NAME: &str = "Selune";

/// The state of a registry sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncState {
    Idle,
    Syncing,
    Failed(String),
}

impl SyncState {
    /// The failure message, when failed. (The group headers render the error
    /// inline.)
    #[allow(dead_code)]
    pub fn error(&self) -> Option<&str> {
        match self {
            SyncState::Failed(error) => Some(error),
            _ => None,
        }
    }
}

/// The static description of one registry: its identity and what the
/// `[registries]` config allows it to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistrySeed {
    /// The registry id (`selune` for the built-in one).
    pub id: String,

    /// The display name for group headers.
    pub name: String,

    /// The registry starts online, syncing its remote source.
    pub remote_first: bool,

    /// Whether the registry has an online source at all.
    pub remote_configured: bool,

    /// The configured `url` of a custom registry, named by the "sync from…"
    /// picker. `None` for the built-in registry (its hosted source is fixed)
    /// and for a registry with no online source.
    pub url: Option<String>,
}

impl RegistrySeed {
    /// The built-in registry; its hosted online source is always there.
    pub fn selune(entry: RegistryEntry) -> Self {
        Self {
            id: SELUNE_REGISTRY.to_string(),
            name: SELUNE_NAME.to_string(),
            remote_first: entry.remote_first,
            remote_configured: true,
            url: None,
        }
    }

    /// A custom registry; only a `url` counts as an online source.
    pub fn custom(registry: &CustomRegistry) -> Self {
        Self {
            id: registry.name.clone(),
            name: registry.name.clone(),
            remote_first: registry.remote_first,
            remote_configured: registry.url.is_some(),
            url: registry.url.clone(),
        }
    }

    /// The built-in Selune registry, which has a bundled catalog of its own.
    pub fn is_builtin(&self) -> bool {
        self.id == SELUNE_REGISTRY
    }
}

/// One row of the "sync from…" picker: a registry and the copy to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncSource {
    /// The registry to sync.
    pub registry: String,

    /// Which copy of it to sync from.
    pub source: RegistrySource,

    /// The row's label, e.g. `Selune · online registry`.
    pub label: String,

    /// A dimmed note after the label: where that copy comes from.
    pub detail: String,
}

/// One registry's popup state: which source it shows, its sync progress, and
/// the providers for the active source. Seeded from the core catalog when the
/// popup opens, then kept current by registry events — the only thing a sync
/// re-reads is the deploy tag, which the event does not carry.
#[derive(Clone, Debug)]
pub struct RegistryState {
    pub seed: RegistrySeed,

    /// The registry shows its online snapshot (once loaded) instead of its
    /// offline one.
    pub online: bool,

    pub state: SyncState,

    /// The providers for the active source: the online snapshot once loaded
    /// (empty until a sync succeeds), else the offline one.
    providers: Vec<Provider>,

    /// The online snapshot the catalog held when this state was seeded, and
    /// whether it held one. Switching sources mid-session shows it without
    /// re-reading the catalog.
    remote_snapshot: Vec<Provider>,
    has_remote: bool,

    /// The offline snapshot failed to load (a broken or missing `path`
    /// file); the group header reports it while offline.
    local_error: Option<String>,

    /// A sync the catalog already failed (the startup seed, or a popup that has
    /// since closed) — reported beside the data the save still holds.
    sync_error: Option<String>,

    /// The deploy tag of the snapshot on show (the built-in registry's save
    /// carries one, Selune's bundled catalog does not).
    deploy_tag: Option<String>,

    /// Whether this state mirrors the process catalog. The test fixtures do
    /// not: they reuse the built-in registry's id without inheriting whatever
    /// the process synced for it.
    from_catalog: bool,
}

impl RegistryState {
    /// Seeds from a `[registries]` entry; the registry starts online when
    /// `remote-first` is set, marking a pending sync when no snapshot is
    /// loaded yet.
    fn new(seed: RegistrySeed) -> Self {
        let catalog = registry_catalog(&seed.id);
        Self::with_snapshot(seed, catalog, true)
    }

    /// Seeds from a catalog snapshot: the process catalog's for a real
    /// registry, an empty one for the test fixtures.
    fn with_snapshot(seed: RegistrySeed, catalog: RegistrySnapshot, from_catalog: bool) -> Self {
        let online = seed.remote_first && seed.remote_configured;
        let has_remote = catalog.remote.is_some();
        let remote_snapshot = catalog.remote.unwrap_or_default();
        let providers = if online {
            remote_snapshot.clone()
        } else {
            catalog.local
        };
        let state = if online && providers.is_empty() {
            SyncState::Syncing
        } else {
            SyncState::Idle
        };
        Self {
            seed,
            online,
            state,
            providers,
            remote_snapshot,
            has_remote,
            local_error: catalog.local_error,
            sync_error: catalog.sync_error,
            deploy_tag: catalog.deploy_tag,
            from_catalog,
        }
    }

    /// The registry id (`selune` for the built-in one). (Grouped list rows.)
    pub fn id(&self) -> &str {
        &self.seed.id
    }

    /// The display name for group headers.
    pub fn name(&self) -> &str {
        &self.seed.name
    }

    /// The deploy tag of the snapshot on show, when it carries one.
    pub fn deploy_tag(&self) -> Option<&str> {
        self.deploy_tag.as_deref()
    }

    /// The group header row for the selectable lists: the registry name plus
    /// a source badge — offline/online and the deploy tag, sync progress or
    /// failure while matching, or a load failure reported whenever the offline
    /// snapshot is the active source.
    pub fn header_line(&self) -> Line<'static> {
        let mut spans = vec![
            Span::raw("  "),
            Span::raw(self.name().to_string())
                .fg(theme::text_dim())
                .add_modifier(Modifier::BOLD),
        ];
        // A load failure is reported while the offline snapshot is the active
        // source; a sync failure always, though a fresh attempt supersedes a
        // recorded one.
        let load_error = self.local_error.as_ref().filter(|_| !self.online);
        let sync_error = match &self.state {
            SyncState::Failed(error) => Some(error),
            SyncState::Syncing => None,
            SyncState::Idle => self.sync_error.as_ref(),
        };
        if let Some(error) = load_error {
            spans.push(Span::raw("  · failed to load — ".to_string()).fg(theme::text_muted()));
            spans.push(Span::raw(error.clone()).fg(theme::error()));
            return Line::from(spans);
        }
        if let Some(error) = sync_error {
            spans.push(Span::raw("  · sync failed — ".to_string()).fg(theme::text_muted()));
            spans.push(Span::raw(error.clone()).fg(theme::error()));
            return Line::from(spans);
        }
        spans.push(if self.state == SyncState::Syncing {
            Span::raw("  · syncing…".to_string()).fg(theme::text_muted())
        } else if self.online {
            Span::raw("  · online".to_string()).fg(theme::accent())
        } else {
            Span::raw("  · offline".to_string()).fg(theme::text_muted())
        });
        if let Some(tag) = self.deploy_tag() {
            spans.push(Span::raw(format!("  · {tag}")).fg(theme::text_muted()));
        }
        Line::from(spans)
    }

    /// The providers for the active source.
    pub fn providers(&self) -> &[Provider] {
        &self.providers
    }

    /// Whether this registry may sync at all.
    fn can_go_online(&self) -> bool {
        self.seed.remote_configured
    }

    /// Switches to the online source: the loaded remote snapshot when the
    /// catalog had one at seeding, otherwise an empty list until a sync
    /// succeeds.
    fn go_online(&mut self) {
        self.online = true;
        self.providers = self.remote_snapshot.clone();
        self.state = if self.has_remote {
            SyncState::Idle
        } else {
            SyncState::Syncing
        };
    }

    /// A sync succeeded: the online snapshot replaces the list. Ignored for
    /// an offline registry (it never syncs).
    fn on_loaded(&mut self, providers: Vec<Provider>) -> bool {
        if !self.online {
            return false;
        }
        self.state = SyncState::Idle;
        self.sync_error = None;
        self.providers = providers.clone();
        self.remote_snapshot = providers;
        self.has_remote = true;
        // A sync may have written a newer save: the deploy tag is metadata the
        // catalog holds, so it is re-read rather than carried in the event.
        if self.from_catalog {
            self.deploy_tag = registry_catalog(&self.seed.id).deploy_tag;
        }
        true
    }

    /// A sync failed; the list keeps whatever it showed.
    fn on_error(&mut self, error: String) {
        self.state = SyncState::Failed(error);
    }
}

/// The registries a popup reads from: one state per configured registry,
/// selune first, in config order. Replaces the single-source view — every
/// registry has the same offline/online duality (a custom registry's `path`
/// file plays the synced save's role), and Ctrl+O picks what to sync from
/// instead of toggling one source.
pub struct RegistryManager {
    registries: Vec<RegistryState>,
}

impl RegistryManager {
    /// Seeds from the `[registries]` config section: the built-in registry
    /// first, then the custom ones in config order. Disabled registries are
    /// not seeded at all — the popups never show them (mirroring the core
    /// catalog, which does not register them).
    pub fn from_config(config: &RegistriesConfig) -> Self {
        Self::new(Self::seeds_from_config(config))
    }

    /// Test-only twin of [`Self::from_config`]: the same descriptors, seeded
    /// from an empty snapshot so nothing the process catalog synced for them —
    /// in this or any other test's core — leaks into the fixture.
    #[cfg(test)]
    pub(crate) fn fixtures_from_config(config: &RegistriesConfig) -> Self {
        Self::fixtures(Self::seeds_from_config(config))
    }

    /// The descriptors `[registries]` configures: the built-in registry first
    /// unless disabled, then the custom ones in config order.
    fn seeds_from_config(config: &RegistriesConfig) -> Vec<RegistrySeed> {
        let selune_entry = config.selune();
        let mut seeds = Vec::new();
        if !selune_entry.disabled {
            seeds.push(RegistrySeed::selune(selune_entry));
        }
        seeds.extend(
            config
                .custom
                .iter()
                .filter(|registry| !registry.disabled)
                .map(RegistrySeed::custom),
        );
        seeds
    }

    /// Seeds from explicit descriptors.
    pub fn new(seeds: impl IntoIterator<Item = RegistrySeed>) -> Self {
        Self {
            registries: seeds.into_iter().map(RegistryState::new).collect(),
        }
    }

    /// The per-registry states, in list order. (The grouped list iterates
    /// these for its header rows.)
    pub fn registries(&self) -> &[RegistryState] {
        &self.registries
    }

    /// One registry's state, when tracked.
    pub fn state(&self, id: &str) -> Option<&RegistryState> {
        self.registries
            .iter()
            .find(|registry| registry.seed.id == id)
    }

    /// The index (in list order) of the first registry whose active snapshot
    /// contains `provider_id` — a catalog id resolves to exactly one registry,
    /// the same first-match rule the union lookup follows. `None` when no
    /// registry's active source knows it.
    pub fn resolving_registry_index(&self, provider_id: &str) -> Option<usize> {
        self.registries
            .iter()
            .position(|registry| registry.providers.iter().any(|p| p.id.0 == provider_id))
    }

    /// The syncs a popup owes its registries: the ones `remote-first` started
    /// and no event has resolved yet.
    pub fn pending_syncs(&self) -> Vec<(String, RegistrySource)> {
        self.registries
            .iter()
            .filter(|registry| registry.state == SyncState::Syncing)
            .map(|registry| (registry.seed.id.clone(), RegistrySource::Online))
            .collect()
    }

    /// Whether Ctrl+O has any effect: some registry has a copy to sync from.
    pub fn can_sync(&self) -> bool {
        self.registries.iter().any(RegistryState::can_go_online)
    }

    /// Whether any tracked registry is syncing.
    pub fn any_syncing(&self) -> bool {
        self.registries
            .iter()
            .any(|registry| registry.state == SyncState::Syncing)
    }

    /// The copies the "sync from…" picker offers, in list order: the built-in
    /// registry's hosted and bundled catalogs, then every custom registry with
    /// a `url`. A registry with no online source cannot be synced at all, so it
    /// is not offered.
    pub fn sync_sources(&self) -> Vec<SyncSource> {
        let mut sources = Vec::new();
        for registry in &self.registries {
            if !registry.can_go_online() {
                continue;
            }
            if registry.seed.is_builtin() {
                sources.push(SyncSource {
                    registry: registry.seed.id.clone(),
                    source: RegistrySource::Online,
                    label: format!("{} · online registry", registry.name()),
                    detail: "the hosted catalog".to_string(),
                });
                sources.push(SyncSource {
                    registry: registry.seed.id.clone(),
                    source: RegistrySource::Builtin,
                    label: format!("{} · builtin registry", registry.name()),
                    detail: "bundled with Shuvarie".to_string(),
                });
                continue;
            }
            sources.push(SyncSource {
                registry: registry.seed.id.clone(),
                source: RegistrySource::Online,
                label: registry.name().to_string(),
                detail: registry.seed.url.clone().unwrap_or_default(),
            });
        }
        sources
    }

    /// Switches the chosen registry to its online source and reports the sync
    /// that is due. `None` when the registry is untracked or cannot sync.
    pub fn begin_sync(
        &mut self,
        id: &str,
        source: RegistrySource,
    ) -> Option<(String, RegistrySource)> {
        let registry = self
            .registries
            .iter_mut()
            .find(|registry| registry.seed.id == id)?;
        if !registry.can_go_online() {
            return None;
        }
        registry.go_online();
        Some((id.to_string(), source))
    }

    /// A sync succeeded for the registry with the given id; `true` when a
    /// tracked online registry resolved and the popup should re-read the
    /// union snapshot. Untracked ids (other registries' syncs) are ignored.
    pub fn on_loaded(&mut self, id: &str, providers: Vec<Provider>) -> bool {
        match self.registries.iter_mut().find(|r| r.seed.id == id) {
            Some(registry) => registry.on_loaded(providers),
            None => false,
        }
    }

    /// A sync failed for the registry with the given id; untracked ids are
    /// ignored.
    pub fn on_error(&mut self, id: &str, error: String) {
        if let Some(registry) = self.registries.iter_mut().find(|r| r.seed.id == id) {
            registry.on_error(error);
        }
    }

    /// Test-only seeding: replaces one registry's provider list (the popup
    /// and state-machine tests need fixture providers instead of whatever
    /// the process-global core catalog currently holds).
    #[cfg(test)]
    pub(crate) fn with_state_providers(mut self, id: &str, providers: Vec<Provider>) -> Self {
        if let Some(registry) = self.registries.iter_mut().find(|r| r.seed.id == id) {
            registry.providers = providers;
        }
        self
    }

    /// Test-only seeding: descriptors read from no process catalog. The
    /// fixtures reuse the built-in registry's id, so a process that already
    /// synced it would otherwise leak its snapshot — and its errors — into
    /// them.
    #[cfg(test)]
    pub(crate) fn fixtures(seeds: impl IntoIterator<Item = RegistrySeed>) -> Self {
        Self {
            registries: seeds
                .into_iter()
                .map(|seed| RegistryState::with_snapshot(seed, RegistrySnapshot::default(), false))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixture managers read no process catalog: the fixtures reuse the
    /// built-in registry's id.
    fn manager(seeds: impl IntoIterator<Item = RegistrySeed>) -> RegistryManager {
        RegistryManager::fixtures(seeds)
    }

    fn seed(id: &str, remote_first: bool) -> RegistrySeed {
        RegistrySeed {
            id: id.to_string(),
            name: id.to_string(),
            remote_first,
            remote_configured: true,
            url: None,
        }
    }

    fn url_seed(id: &str) -> RegistrySeed {
        RegistrySeed {
            url: Some(format!("https://example.test/{id}.json")),
            ..seed(id, false)
        }
    }

    fn path_only_seed(id: &str) -> RegistrySeed {
        RegistrySeed {
            remote_configured: false,
            ..seed(id, false)
        }
    }

    #[test]
    fn offline_by_default() {
        let manager = manager([seed("selune", false)]);
        let registry = manager.state("selune").unwrap();
        assert!(!registry.online);
        assert_eq!(registry.state, SyncState::Idle);
        assert!(manager.pending_syncs().is_empty());
    }

    #[test]
    fn remote_first_starts_online_and_needs_a_sync() {
        let manager = manager([seed("selune", true)]);
        let registry = manager.state("selune").unwrap();
        assert!(registry.online);
        assert_eq!(registry.state, SyncState::Syncing);
        assert_eq!(
            manager.pending_syncs(),
            vec![("selune".to_string(), RegistrySource::Online)]
        );
    }

    #[test]
    fn from_config_seeds_selune_then_customs_in_order() {
        let config = RegistriesConfig {
            custom: vec![CustomRegistry {
                name: "acme".to_string(),
                url: Some("https://example.com/providers.json".to_string()),
                ..CustomRegistry::default()
            }],
            ..RegistriesConfig::default()
        };
        let manager = RegistryManager::fixtures_from_config(&config);
        let ids: Vec<&str> = manager.registries().iter().map(|r| r.id()).collect();
        assert_eq!(ids, vec!["selune", "acme"]);
        assert_eq!(manager.state("selune").unwrap().name(), "Selune");
        assert_eq!(manager.state("acme").unwrap().name(), "acme");
    }

    #[test]
    fn from_config_skips_disabled_registries() {
        let mut config = RegistriesConfig::default();
        config.entries.insert(
            "selune".to_string(),
            RegistryEntry {
                disabled: true,
                remote_first: false,
            },
        );
        config.custom.push(CustomRegistry {
            name: "sleepy".to_string(),
            disabled: true,
            ..CustomRegistry::default()
        });
        let manager = RegistryManager::fixtures_from_config(&config);
        assert_eq!(
            manager.registries().len(),
            0,
            "disabled registries seed no popup group at all"
        );
        assert!(!manager.can_sync());
        assert!(manager.pending_syncs().is_empty());
        assert!(manager.sync_sources().is_empty());
    }

    #[test]
    fn sync_sources_offer_the_builtin_copies_then_custom_urls() {
        let manager = manager([
            RegistrySeed::selune(RegistryEntry::default()),
            url_seed("acme"),
            path_only_seed("local-only"),
        ]);
        let sources = manager.sync_sources();
        let rows: Vec<(&str, RegistrySource, &str)> = sources
            .iter()
            .map(|source| {
                (
                    source.registry.as_str(),
                    source.source,
                    source.label.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("selune", RegistrySource::Online, "Selune · online registry"),
                (
                    "selune",
                    RegistrySource::Builtin,
                    "Selune · builtin registry"
                ),
                ("acme", RegistrySource::Online, "acme"),
            ],
            "the bundled copies lead, path-only registries are never offered"
        );
        assert_eq!(
            sources[2].detail, "https://example.test/acme.json",
            "a custom row names the url it syncs from"
        );
    }

    #[test]
    fn begin_sync_switches_the_registry_online_and_reports_the_sync() {
        let mut manager = manager([seed("selune", false), path_only_seed("local-only")]);
        assert_eq!(
            manager.begin_sync("selune", RegistrySource::Builtin),
            Some(("selune".to_string(), RegistrySource::Builtin))
        );
        assert!(manager.state("selune").unwrap().online);
        assert_eq!(manager.state("selune").unwrap().state, SyncState::Syncing);
        assert_eq!(
            manager.begin_sync("local-only", RegistrySource::Online),
            None,
            "a registry with no online source cannot be synced"
        );
        assert_eq!(manager.begin_sync("nowhere", RegistrySource::Online), None);
    }

    #[test]
    fn begin_sync_is_idempotent_when_loaded() {
        let mut manager = manager([seed("selune", true)]);
        assert_eq!(
            manager.begin_sync("selune", RegistrySource::Online),
            Some(("selune".to_string(), RegistrySource::Online))
        );
        // The loaded event resolves the sync…
        assert!(manager.on_loaded("selune", vec![]));
        assert_eq!(manager.state("selune").unwrap().state, SyncState::Idle);
        // …and syncing again asks for another round: a sync is never skipped.
        assert_eq!(
            manager.begin_sync("selune", RegistrySource::Online),
            Some(("selune".to_string(), RegistrySource::Online))
        );
    }

    #[test]
    fn path_only_registry_has_no_online_source() {
        let mut manager = manager([path_only_seed("local-only")]);
        assert!(!manager.can_sync());
        assert!(
            manager
                .begin_sync("local-only", RegistrySource::Online)
                .is_none()
        );
        assert!(manager.state("local-only").unwrap().providers().is_empty());
    }

    #[test]
    fn loaded_and_error_events_route_by_id() {
        let mut manager = manager([seed("selune", false), seed("acme", false)]);
        manager.begin_sync("selune", RegistrySource::Online);
        manager.begin_sync("acme", RegistrySource::Online);

        assert!(
            !manager.on_loaded("local-only", vec![]),
            "untracked registries resolve nothing"
        );
        manager.on_error("local-only", "boom".to_string());

        manager.on_error("acme", "boom".to_string());
        assert_eq!(
            manager.state("acme").unwrap().state,
            SyncState::Failed("boom".to_string())
        );
        assert_eq!(
            manager.state("selune").unwrap().state,
            SyncState::Syncing,
            "another registry's failure does not mark this one"
        );

        assert!(manager.on_loaded("acme", vec![]));
        assert_eq!(manager.state("acme").unwrap().state, SyncState::Idle);
    }

    #[test]
    fn loaded_event_is_ignored_while_offline() {
        let mut manager = manager([seed("selune", false)]);
        assert!(!manager.on_loaded("selune", vec![]));
        assert_eq!(manager.state("selune").unwrap().state, SyncState::Idle);
    }

    /// A provider stub — the resolution check only reads its id.
    fn provider_stub(id: &str) -> Provider {
        Provider {
            name: format!("{id} Co"),
            id: selune::InferenceProvider(id.to_string()),
            api_key: None,
            auth: None,
            api_endpoint: None,
            doc: None,
            r#type: None,
            dialect: None,
            peaks: None,
            default_large_model_id: None,
            default_small_model_id: None,
            models: Vec::new(),
            default_headers: None,
        }
    }

    #[test]
    fn resolving_registry_prefers_the_first_registry_that_knows_an_id() {
        // Resolution follows registry order: the first registry whose active
        // snapshot knows the id wins, even when a later one knows it too.
        let manager = manager([seed("selune", false), seed("acme", false)])
            .with_state_providers("selune", vec![provider_stub("shared")])
            .with_state_providers(
                "acme",
                vec![provider_stub("shared"), provider_stub("acme-only")],
            );
        assert_eq!(
            manager.resolving_registry_index("shared"),
            Some(0),
            "the first registry knowing the id wins"
        );
        assert_eq!(manager.resolving_registry_index("acme-only"), Some(1));
        assert_eq!(manager.resolving_registry_index("nowhere"), None);
    }

    /// The header's flat text, for badge assertions.
    fn header_text(header: &Line<'_>) -> String {
        header
            .spans
            .iter()
            .map(|span| span.content.clone().into_owned())
            .collect()
    }

    #[test]
    fn header_name_and_badges_reflect_the_source_state() {
        let manager = manager([seed("selune", false)]);

        let header = manager.state("selune").unwrap().header_line();
        assert!(header_text(&header).starts_with("  selune"), "{header:?}");
        assert!(header_text(&header).contains("· offline"));

        let mut manager = manager;
        manager.registries[0].state = SyncState::Failed("boom".to_string());
        let header = manager.state("selune").unwrap().header_line();
        assert!(
            header_text(&header).contains("· sync failed — boom"),
            "{header:?}"
        );

        manager.registries[0].online = true;
        manager.registries[0].state = SyncState::Idle;
        let header = manager.state("selune").unwrap().header_line();
        assert!(header_text(&header).contains("· online"), "{header:?}");
    }

    #[test]
    fn header_carries_the_deploy_tag_of_the_snapshot() {
        let mut manager = manager([seed("selune", false)]);
        manager.registries[0].deploy_tag = Some("deploy-2026121501".to_string());
        let header = manager.state("selune").unwrap().header_line();
        assert!(
            header_text(&header).contains("· deploy-2026121501"),
            "{header:?}"
        );
    }

    #[test]
    fn header_name_shows_the_display_name() {
        let manager = manager([RegistrySeed::selune(RegistryEntry::default())]);
        let header = manager.state("selune").unwrap().header_line();
        assert!(header_text(&header).starts_with("  Selune"), "{header:?}");
    }

    #[test]
    fn header_reports_a_local_load_failure_while_offline() {
        let mut manager = manager([path_only_seed("local-only")]);
        manager.registries[0].local_error = Some("read failed: boom".to_string());
        manager.registries[0].providers.clear();
        let header = manager.state("local-only").unwrap().header_line();
        let text = header_text(&header);
        assert!(
            text.contains("· failed to load — read failed: boom"),
            "{header:?}"
        );
    }

    #[test]
    fn a_sync_in_flight_beats_a_stale_local_load_failure() {
        let mut manager = manager([seed("selune", false)]);
        manager.registries[0].local_error = Some("read failed: boom".to_string());
        manager.begin_sync("selune", RegistrySource::Online);
        let header = manager.state("selune").unwrap().header_line();
        let text = header_text(&header);
        assert!(text.contains("· syncing…"), "{header:?}",);
        assert!(!text.contains("failed to load"));
    }

    #[test]
    fn header_reports_a_recorded_sync_failure_beside_the_saved_data() {
        let mut manager = manager([seed("selune", false)]);
        manager.registries[0].sync_error = Some("unexpected status code: 503".to_string());
        let header = manager.state("selune").unwrap().header_line();
        assert!(
            header_text(&header).contains("· sync failed — unexpected status code: 503"),
            "{header:?}"
        );

        // A sync in flight supersedes the stale failure…
        manager.begin_sync("selune", RegistrySource::Online);
        let header = manager.state("selune").unwrap().header_line();
        assert!(header_text(&header).contains("· syncing…"), "{header:?}");

        // …and a successful one clears it.
        assert!(manager.on_loaded("selune", vec![]));
        assert_eq!(manager.state("selune").unwrap().sync_error, None);
        let header = manager.state("selune").unwrap().header_line();
        assert!(header_text(&header).contains("· online"), "{header:?}");
    }
}
