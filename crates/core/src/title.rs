//! Session title drafting. By default (`ui.title` without `auto-gen`) a new
//! session gets a built-in title: a random "Adjective Noun" pair of
//! medieval-fantasy words ([`builtin`]), with no LLM involved. `auto-gen` opts
//! into the LLM drafting described here — right after a session's first user
//! prompt creates the session, the configured (or active) provider's default
//! small model drafts a title for it in a fire-and-forget side call (no tools,
//! one turn). The same call is available on demand through the `gen-title`
//! command. The built-in title stands until the generated title arrives; the
//! compare-and-swap store write upgrades it without clobbering a manual rename
//! that landed meanwhile. `llm { … }` only carries the settings for the call.

use std::sync::{Arc, Mutex};

use shuvarie_config::Connections;
use shuvarie_llm::{ProviderClient, StreamItem, TokenUsage, WorkerRequest};
use uuid::Uuid;

/// Adjectives for the built-in session titles: medieval-fantasy words in the
/// spirit of D&D and Divinity.
pub const BUILTIN_ADJECTIVES: &[&str] = &[
    "Abyssal",
    "Ancient",
    "Arcane",
    "Ascendant",
    "Astral",
    "Battleworn",
    "Bewitched",
    "Blessed",
    "Blighted",
    "Brimstone",
    "Celestial",
    "Crimson",
    "Cunning",
    "Cursed",
    "Dawnlit",
    "Deathless",
    "Divine",
    "Dread",
    "Duskborn",
    "Echoing",
    "Eldritch",
    "Emberlit",
    "Emerald",
    "Enchanted",
    "Erudite",
    "Exalted",
    "Exiled",
    "Fabled",
    "Fallen",
    "Fey",
    "Flickering",
    "Forbidden",
    "Forsaken",
    "Frostbound",
    "Gilded",
    "Gleaming",
    "Glimmering",
    "Golden",
    "Graveborn",
    "Grim",
    "Hallowed",
    "Hidden",
    "Hollow",
    "Howling",
    "Infernal",
    "Kindled",
    "Misty",
    "Moonlit",
    "Obsidian",
    "Otherworldly",
    "Primordial",
    "Profane",
    "Radiant",
    "Riven",
    "Ruby",
    "Runed",
    "Runic",
    "Sacred",
    "Sanctified",
    "Sapphire",
    "Shattered",
    "Shimmering",
    "Shrouded",
    "Silent",
    "Silver",
    "Sorcerous",
    "Sovereign",
    "Stalwart",
    "Starry",
    "Stormborn",
    "Sundered",
    "Sunforged",
    "Tempered",
    "Thaumic",
    "Thorned",
    "Umbral",
    "Unhallowed",
    "Unseen",
    "Unwritten",
    "Valiant",
    "Veiled",
    "Venerated",
    "Verdant",
    "Wandering",
    "Warded",
    "Wayward",
    "Whispering",
    "Wicked",
    "Wild",
    "Wizened",
];

/// Nouns for the built-in session titles: fantasy creatures, classes, places
/// and relics in the spirit of D&D and Divinity.
pub const BUILTIN_NOUNS: &[&str] = &[
    "Amulet",
    "Archmage",
    "Arcanist",
    "Banshee",
    "Barbarian",
    "Bard",
    "Basilisk",
    "Bastion",
    "Battlemage",
    "Beholder",
    "Blade",
    "Cauldron",
    "Chalice",
    "Chimera",
    "Chronicle",
    "Citadel",
    "Cleric",
    "Covenant",
    "Crown",
    "Crypt",
    "Cryomancer",
    "Djinn",
    "Drake",
    "Dragon",
    "Druid",
    "Dwarf",
    "Elemental",
    "Elf",
    "Grimoire",
    "Godwoken",
    "Golem",
    "Griffin",
    "Herald",
    "Hippogriff",
    "Hydra",
    "Knight",
    "Kraken",
    "Lantern",
    "Leviathan",
    "Lich",
    "Lizard",
    "Manticore",
    "Monk",
    "Necromancer",
    "Oath",
    "Oracle",
    "Owlbear",
    "Paladin",
    "Pegasus",
    "Phoenix",
    "Pilgrim",
    "Portal",
    "Prophecy",
    "Pyromancer",
    "Ranger",
    "Relic",
    "Rogue",
    "Rune",
    "Runecaster",
    "Sanctum",
    "Scroll",
    "Seeker",
    "Sentinel",
    "Shrine",
    "Sigil",
    "Sorcerer",
    "Sourcerer",
    "Specter",
    "Spellblade",
    "Sphinx",
    "Spire",
    "Squire",
    "Staff",
    "Swordmaster",
    "Talisman",
    "Tome",
    "Unicorn",
    "Voidwoken",
    "Warden",
    "Warlock",
    "Wizard",
    "Wraith",
    "Wyvern",
];

/// A built-in session title: a random "Adjective Noun" pair from
/// [`BUILTIN_ADJECTIVES`] and [`BUILTIN_NOUNS`], capped at `max_chars` (the
/// `ui.title` `max-chars` property). Pairs that fit the cap are preferred; if
/// none fit, the shortest pair is truncated to `max_chars`.
pub fn builtin(max_chars: usize) -> String {
    let pairs: Vec<(&str, &str)> = BUILTIN_ADJECTIVES
        .iter()
        .flat_map(|adjective| BUILTIN_NOUNS.iter().map(move |noun| (*adjective, *noun)))
        .collect();
    let fitting: Vec<(&str, &str)> = pairs
        .iter()
        .copied()
        .filter(|(adjective, noun)| pair_len(adjective, noun) <= max_chars)
        .collect();
    if fitting.is_empty() {
        // `max-chars` is too small for any pair: truncate the shortest one.
        let (adjective, noun) = pairs
            .iter()
            .copied()
            .min_by_key(|(adjective, noun)| pair_len(adjective, noun))
            .expect("built-in title word lists are not empty");
        return format!("{adjective} {noun}")
            .chars()
            .take(max_chars)
            .collect();
    }
    let (adjective, noun) = fitting[random_index(fitting.len())];
    format!("{adjective} {noun}")
}

/// Characters in the "Adjective Noun" title `adjective` and `noun` spell.
fn pair_len(adjective: &str, noun: &str) -> usize {
    adjective.chars().count() + 1 + noun.chars().count()
}

/// A random index in `0..len` (`len > 0`), taken from a v4 UUID's random bits.
fn random_index(len: usize) -> usize {
    (Uuid::new_v4().as_u128() % len as u128) as usize
}

const DEFAULT_TITLE_PREAMBLE: &str = "\
You write session titles for an agentic coding assistant. You will be given \
the user's first message in a new session. Reply with a short title that \
names the session's task or topic.\n\n\
Rules:\n\
- Reply with the title only: no quotes, no markup, no explanation, no \
trailing punctuation.\n\
- At most six words, in the language of the user's message.\n\
- Name the task or topic, skipping filler: greetings, \"help me\", \
\"please\", and pleasantries.";

/// How much of the user's first prompt is sent to the title model.
const PROMPT_MAX_CHARS: usize = 2_000;
/// Cap for the generated title.
const TITLE_MAX_CHARS: usize = 64;

/// The provider connection name and model id a title call should run on: the
/// configured provider/model when given, otherwise the active connection and
/// its catalog's default small model. `None` when the (active or configured)
/// provider connection is unknown, has no catalog entry, or defines no small
/// model — and for an unset provider when no provider is active.
pub fn resolve_model(
    connections: &Connections,
    provider: Option<&str>,
    model: Option<&str>,
) -> Option<(String, String)> {
    let name = match provider {
        Some(name) => name.to_string(),
        None => connections.active.as_ref()?.provider.clone(),
    };
    let pc = connections.providers.get(&name)?;
    if let Some(model) = model {
        return Some((name, model.to_string()));
    }
    let providers = crate::catalog::providers();
    let catalog = crate::catalog::find_provider(&providers, pc.catalog_id()?)?;
    let model = catalog.default_small_model()?.to_string();
    Some((name, model))
}

/// Ask `model` to title the session from the user's first prompt. `preamble`
/// overrides the built-in title system prompt. Returns the sanitized reply, or
/// `Ok(None)` when the reply holds nothing usable (or the prompt is blank) — the
/// provisional title stands — and `Err(reason)` when the call itself failed.
pub async fn generate(
    client: &ProviderClient,
    model: &str,
    preamble: Option<&str>,
    prompt: &str,
) -> Result<Option<String>, String> {
    let prompt: String = prompt.trim().chars().take(PROMPT_MAX_CHARS).collect();
    if prompt.is_empty() {
        return Ok(None);
    }
    let task = format!(
        "Write the session title for the following first message of a new \
         session.\n\n---\n{prompt}\n---"
    );
    let (activity_tx, mut activity_rx) = tokio::sync::mpsc::channel::<StreamItem>(16);
    let req = WorkerRequest {
        client: client.clone(),
        parent: "title".to_string(),
        model: model.to_string(),
        preamble: preamble.unwrap_or(DEFAULT_TITLE_PREAMBLE).to_string(),
        task,
        tools: Vec::new(),
        activity_tx,
        usage: Arc::new(Mutex::new(TokenUsage::default())),
        max_turns: 1,
        context_budget: None,
        max_tokens: None,
    };
    // The title call's activity has no consumer: close the receiver up front so
    // a streaming reply (more than the channel's 16 buffered items) never
    // blocks the worker on a full channel while the call is in flight. Sends
    // then fail immediately, and the drain below only reads whatever was
    // buffered before the close — a leaked sender (e.g. one kept alive inside
    // an agent hook) cannot hang the title call either.
    activity_rx.close();
    let reply = client.run_worker(&req).await?;
    while activity_rx.recv().await.is_some() {}
    Ok(clean(&reply))
}

/// Sanitize a model reply into a single-line title: the first non-empty
/// line, markup stripped, whitespace collapsed, trailing sentence
/// punctuation dropped, capped at [`TITLE_MAX_CHARS`] (trimmed to a word
/// boundary). `None` when nothing usable remains.
fn clean(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let stripped = line
        .trim_matches(|c: char| matches!(c, '"' | '`' | '“' | '”' | '‘' | '’' | '*' | '#' | '-'));
    let mut title: String = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    while title.ends_with(['.', '!', '。', '！']) {
        title.pop();
    }
    if title.chars().count() > TITLE_MAX_CHARS {
        let cut: String = title.chars().take(TITLE_MAX_CHARS).collect();
        title = match cut.rfind(' ') {
            Some(space) if space >= TITLE_MAX_CHARS / 2 => cut[..space].to_string(),
            _ => cut,
        };
    }
    if title.is_empty() { None } else { Some(title) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuvarie_config::{Active, ProviderConfig};

    #[test]
    fn clean_takes_the_first_line_and_strips_markup() {
        assert_eq!(
            clean("\"Fix flaky auth retry\"\n\nSome trailing chatter"),
            Some("Fix flaky auth retry".to_string())
        );
        assert_eq!(
            clean("**Refactor db module**"),
            Some("Refactor db module".to_string())
        );
        assert_eq!(clean("- Fix login bug."), Some("Fix login bug".to_string()));
        assert_eq!(clean("Fix   login\tbug"), Some("Fix login bug".to_string()));
    }

    #[test]
    fn clean_caps_long_titles_at_a_word_boundary() {
        let cleaned =
            clean("Fix a very long session title that keeps going and going beyond the cap")
                .unwrap();
        assert!(cleaned.chars().count() <= TITLE_MAX_CHARS);
        assert_eq!(
            cleaned,
            "Fix a very long session title that keeps going and going beyond"
        );
    }

    #[test]
    fn clean_drops_empty_replies() {
        assert_eq!(clean(""), None);
        assert_eq!(clean("   \n  \"\"  "), None);
        assert_eq!(clean("..."), None);
    }

    #[test]
    fn builtin_title_is_an_adjective_noun_pair() {
        for _ in 0..50 {
            let title = builtin(usize::MAX);
            let (adjective, noun) = title.split_once(' ').expect("an adjective and a noun");
            assert!(
                BUILTIN_ADJECTIVES.contains(&adjective),
                "unknown adjective in {title:?}"
            );
            assert!(BUILTIN_NOUNS.contains(&noun), "unknown noun in {title:?}");
        }
    }

    #[test]
    fn builtin_title_respects_max_chars() {
        for _ in 0..100 {
            assert!(builtin(20).chars().count() <= 20);
            assert!(builtin(30).chars().count() <= 30);
        }
        // Smaller than any pair: the shortest pair is truncated to the cap.
        assert!(builtin(5).chars().count() <= 5);
        assert!(builtin(0).is_empty());
    }

    #[test]
    fn builtin_title_varies_between_calls() {
        let titles: std::collections::HashSet<String> =
            (0..50).map(|_| builtin(usize::MAX)).collect();
        assert!(titles.len() > 1, "every title was identical: {titles:?}");
    }

    #[test]
    fn builtin_word_lists_have_no_duplicates() {
        let adjectives: std::collections::HashSet<_> = BUILTIN_ADJECTIVES.iter().collect();
        assert_eq!(adjectives.len(), BUILTIN_ADJECTIVES.len());
        let nouns: std::collections::HashSet<_> = BUILTIN_NOUNS.iter().collect();
        assert_eq!(nouns.len(), BUILTIN_NOUNS.len());
    }

    fn connections_with(provider: &str, catalog_id: &str) -> Connections {
        let mut connections = Connections::default();
        connections.providers.insert(
            provider.to_string(),
            ProviderConfig::new(provider, catalog_id, None, None),
        );
        connections
    }

    /// The default small model the live catalog declares for `catalog_id`.
    /// Read from the catalog rather than pinned, so a registry bump that renames
    /// a model does not fail the test.
    fn catalog_default_small_model(catalog_id: &str) -> String {
        let providers = crate::catalog::providers();
        let provider = crate::catalog::find_provider(&providers, catalog_id)
            .unwrap_or_else(|| panic!("no catalog provider `{catalog_id}`"));
        provider
            .default_small_model()
            .unwrap_or_else(|| panic!("catalog provider `{catalog_id}` has no models"))
            .to_string()
    }

    #[test]
    fn resolve_model_defaults_to_the_active_provider_small_model() {
        let mut connections = connections_with("Anthropic", "anthropic");
        connections.active = Some(Active {
            provider: "Anthropic".to_string(),
            model: Some("claude-sonnet-4-5".to_string()),
            variant: None,
            subagent_model: None,
        });
        let (name, model) = resolve_model(&connections, None, None).unwrap();
        assert_eq!(name, "Anthropic");
        // The active model is ignored: the catalog's default small model wins.
        assert_eq!(model, catalog_default_small_model("anthropic"));
    }

    #[test]
    fn resolve_model_honors_the_configured_provider_and_model() {
        let mut connections = connections_with("Anthropic", "anthropic");
        connections.providers.insert(
            "Openai".to_string(),
            ProviderConfig::new("Openai", "openai", None, None),
        );
        connections.active = Some(Active {
            provider: "Anthropic".to_string(),
            model: Some("claude-sonnet-4-5".to_string()),
            variant: None,
            subagent_model: None,
        });
        // An explicit provider: its own catalog's default small model.
        let (name, model) = resolve_model(&connections, Some("Openai"), None).unwrap();
        assert_eq!(name, "Openai");
        assert_eq!(model, catalog_default_small_model("openai"));
        // An explicit model is used verbatim, skipping the catalog.
        let (name, model) =
            resolve_model(&connections, Some("Openai"), Some("gpt-5-nano")).unwrap();
        assert_eq!(name, "Openai");
        assert_eq!(model, "gpt-5-nano");
    }

    #[test]
    fn resolve_model_skips_without_an_active_or_known_provider() {
        assert_eq!(resolve_model(&Connections::default(), None, None), None);
        let connections = connections_with("weird", "not-a-catalog-id");
        assert_eq!(resolve_model(&connections, None, None), None);
        // An unknown configured provider never resolves, active or not.
        assert_eq!(resolve_model(&connections, Some("ghost"), None), None);
        let unlisted = Connections {
            active: Some(Active {
                provider: "ghost".to_string(),
                model: None,
                variant: None,
                subagent_model: None,
            }),
            ..Connections::default()
        };
        assert_eq!(resolve_model(&unlisted, None, None), None);
        // But an explicit model needs no catalog entry.
        assert_eq!(
            resolve_model(&connections, Some("weird"), Some("m")),
            Some(("weird".to_string(), "m".to_string()))
        );
    }
}
