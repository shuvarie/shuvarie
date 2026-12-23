use super::*;
use crate::config_kdl;

#[test]
fn registries_section_parses() {
    let text = r#"
            registries {
                selune {
                    disabled #true
                    remote-first #true
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert!(parsed.registries.selune().disabled);
    assert!(parsed.registries.selune().remote_first);
    assert_eq!(parsed.registries.entries.len(), 1);
}

#[test]
fn registries_section_absent_is_default() {
    let parsed = config_kdl::from_kdl("ui { frame-rate 30 }").unwrap();
    assert_eq!(parsed.registries, RegistriesConfig::default());
    assert!(!parsed.registries.entry("selune").disabled);
    assert!(!parsed.registries.entry("selune").remote_first);
}

#[test]
fn registries_bare_nodes_parse_as_defaults() {
    let text = r#"
            registries {
                selune
                vendor-x {
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(parsed.registries.selune(), RegistryEntry::default());
    assert_eq!(
        parsed.registries.entry("vendor-x"),
        RegistryEntry::default()
    );
}

#[test]
fn registries_unknown_names_round_trip() {
    let text = r#"
            registries {
                selune {
                    remote-first #true
                }
                vendor-x {
                    disabled #true
                }
                vendor-y
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(parsed.registries.entries.len(), 3);
    assert!(parsed.registries.entry("vendor-x").disabled);

    let out = config_kdl::to_kdl(&parsed).unwrap();
    assert!(out.contains("registries"), "body: {out}");
    assert!(out.contains("remote-first #true"), "body: {out}");
    assert!(out.contains("vendor-x"), "body: {out}");
    assert!(
        out.contains("vendor-y"),
        "default entry stays declared: {out}"
    );
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn registries_default_selune_omitted_on_save() {
    let text = config_kdl::to_kdl(&Config::default()).unwrap();
    assert!(!text.contains("registries"), "body: {text}");

    let mut config = Config::default();
    config.registries.entries.insert(
        "selune".to_string(),
        RegistryEntry {
            disabled: false,
            remote_first: true,
        },
    );
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("selune {"), "body: {text}");
    assert!(text.contains("remote-first #true"), "body: {text}");
    assert!(!text.contains("disabled"), "default flag omitted: {text}");
}

#[test]
fn registries_duplicate_entry_is_an_error() {
    for text in [
        r"registries {
                selune { disabled }
                selune
            }",
        r"registries {
                vendor-x
                vendor-x { disabled }
            }",
    ] {
        let err = config_kdl::from_kdl(text).unwrap_err();
        let ConfigError::Parse(parse_err) = err else {
            panic!("expected config parse error");
        };
        assert!(parse_err.message.contains("duplicate"), "{parse_err}");
    }
}

#[test]
fn registries_chain_merges_keywise() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");

    std::fs::write(
        &global,
        r#"
            registries {
                selune {
                    remote-first #true
                }
                vendor-global {
                    disabled
                }
            }
            "#,
    )
    .unwrap();
    std::fs::write(
        &top,
        r#"
            registries {
                vendor-top
            }
            "#,
    )
    .unwrap();

    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    assert!(
        config.registries.selune().remote_first,
        "selune only global defines survives"
    );
    assert!(
        config.registries.entries.contains_key("vendor-global"),
        "unknown registry only global defines survives"
    );
    assert!(
        config.registries.entries.contains_key("vendor-top"),
        "unknown registry from the winning layer lands"
    );
}

#[test]
fn registries_entry_lookup() {
    let mut config = Config::default();
    config.registries.entries.insert(
        "selune".to_string(),
        RegistryEntry {
            disabled: true,
            remote_first: false,
        },
    );
    config.registries.entries.insert(
        "vendor-x".to_string(),
        RegistryEntry {
            disabled: false,
            remote_first: true,
        },
    );
    assert!(config.registries.selune().disabled);
    assert!(config.registries.entry("vendor-x").remote_first);
    assert_eq!(
        config.registries.entry("vendor-y"),
        RegistryEntry::default()
    );
}

#[test]
fn registries_custom_block_parses() {
    let text = r#"
            registries {
                selune {
                    disabled #false
                    remote-first #false
                }

                registry {
                    name "My registry"
                    url "https://example.com/provider.json"
                    path "/path/to/local/provider.json"
                    headers {
                        Authorization "Bearer $MY_TOKEN"
                        X-Source "vendor"
                    }
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert!(!parsed.registries.selune().disabled);
    assert_eq!(parsed.registries.entries.len(), 1);
    assert_eq!(parsed.registries.custom.len(), 1);
    let registry = parsed.registries.custom_named("My registry").unwrap();
    assert_eq!(
        registry.url.as_deref(),
        Some("https://example.com/provider.json")
    );
    assert_eq!(
        registry.path.as_deref(),
        Some(std::path::Path::new("/path/to/local/provider.json"))
    );
    assert_eq!(
        registry.headers,
        vec![
            ("Authorization".to_string(), "Bearer $MY_TOKEN".to_string()),
            ("X-Source".to_string(), "vendor".to_string()),
        ]
    );
    assert!(!registry.disabled);
    assert!(!registry.remote_first);
}

#[test]
fn registries_custom_slashdashed_children_are_ignored() {
    let text = r#"
            registries {
                registry {
                    name "My registry"
                    url "https://example.com/provider.json"
                    /-path "/path/to/local/provider.json"
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let registry = parsed.registries.custom_named("My registry").unwrap();
    assert!(registry.path.is_none());
}

#[test]
fn registries_custom_toggles_parse() {
    let text = r#"
            registries {
                registry {
                    name "A"
                    path "/a.json"
                    disabled #true
                    remote-first #true
                }
                registry {
                    name "B"
                    url "https://example.com/b.json"
                    enabled #true
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let a = parsed.registries.custom_named("A").unwrap();
    assert!(a.disabled);
    assert!(a.remote_first);
    assert!(a.url.is_none());
    let b = parsed.registries.custom_named("B").unwrap();
    assert!(!b.disabled, "`enabled #true` keeps the registry enabled");
    assert!(!b.remote_first);
}

#[test]
fn registries_custom_headers_keep_file_order() {
    let text = r#"
            registries {
                registry {
                    name "A"
                    url "https://example.com/a.json"
                    headers {
                        Z-Auth "z"
                        A-Auth "a"
                    }
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let registry = parsed.registries.custom_named("A").unwrap();
    assert_eq!(
        registry.headers,
        vec![
            ("Z-Auth".to_string(), "z".to_string()),
            ("A-Auth".to_string(), "a".to_string()),
        ]
    );

    let out = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn registries_custom_round_trips() {
    let text = r#"
            registries {
                selune {
                    remote-first #true
                }
                vendor-reserved

                registry {
                    name "My registry"
                    url "https://example.com/provider.json"
                    path "/path/to/local/provider.json"
                    headers {
                        Authorization "Bearer token"
                    }
                    disabled
                }
                registry {
                    name "Second"
                    path "relative/snapshot.json"
                    remote-first #true
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(parsed.registries.custom.len(), 2);

    let out = config_kdl::to_kdl(&parsed).unwrap();
    assert!(out.contains("registries"), "body: {out}");
    assert!(out.contains("My registry"), "body: {out}");
    assert!(
        out.contains("https://example.com/provider.json"),
        "body: {out}"
    );
    assert!(out.contains("Bearer token"), "body: {out}");
    assert!(out.contains("vendor-reserved"), "body: {out}");
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn registries_custom_requires_a_name() {
    for text in [
        r#"registries {
                registry {
                    url "https://example.com/provider.json"
                }
            }"#,
        r#"registries {
                registry {
                    name ""
                    url "https://example.com/provider.json"
                }
            }"#,
    ] {
        let err = config_kdl::from_kdl(text).unwrap_err();
        let ConfigError::Parse(parse_err) = err else {
            panic!("expected config parse error");
        };
        assert!(parse_err.message.contains("name"), "{parse_err}");
    }
}

#[test]
fn registries_custom_requires_a_source() {
    let err = config_kdl::from_kdl(
        r#"registries {
                registry {
                    name "My registry"
                }
            }"#,
    )
    .unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert!(
        parse_err.message.contains("requires a `url` or a `path`"),
        "{parse_err}"
    );
}

#[test]
fn registries_custom_url_scheme_is_validated() {
    let err = config_kdl::from_kdl(
        r#"registries {
                registry {
                    name "My registry"
                    url "ftp://example.com/provider.json"
                }
            }"#,
    )
    .unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert!(
        parse_err.message.contains("http:// or https://"),
        "{parse_err}"
    );
}

#[test]
fn registries_custom_unknown_child_is_an_error() {
    let err = config_kdl::from_kdl(
        r#"registries {
                registry {
                    name "My registry"
                    url "https://example.com/provider.json"
                    urls "https://example.com/other.json"
                }
            }"#,
    )
    .unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert!(parse_err.message.contains("unknown node"), "{parse_err}");
}

#[test]
fn registries_custom_name_clashes_are_errors() {
    for text in [
        // against the built-in selune registry
        r#"registries {
                registry {
                    name "selune"
                    url "https://example.com/provider.json"
                }
            }"#,
        // against a flag-only reserved name
        r#"registries {
                vendor-x
                registry {
                    name "vendor-x"
                    url "https://example.com/provider.json"
                }
            }"#,
        // and the reverse orders
        r#"registries {
                selune
                registry {
                    name "selune"
                    url "https://example.com/provider.json"
                }
            }"#,
        r#"registries {
                registry {
                    name "vendor-x"
                    path "/x.json"
                }
                vendor-x
            }"#,
        // against another custom registry
        r#"registries {
                registry {
                    name "A"
                    url "https://example.com/a.json"
                }
                registry {
                    name "A"
                    url "https://example.com/other.json"
                }
            }"#,
    ] {
        let err = config_kdl::from_kdl(text).unwrap_err();
        let ConfigError::Parse(parse_err) = err else {
            panic!("expected config parse error");
        };
        assert!(parse_err.message.contains("duplicate"), "{parse_err}");
    }
}

#[test]
fn registries_custom_chain_merges_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");

    std::fs::write(
        &global,
        r#"
            registries {
                registry {
                    name "Shared"
                    url "https://global.example.com/provider.json"
                }
                registry {
                    name "Global only"
                    path "/global.json"
                }
            }
            "#,
    )
    .unwrap();
    std::fs::write(
        &top,
        r#"
            registries {
                registry {
                    name "Shared"
                    url "https://top.example.com/provider.json"
                    remote-first #true
                }
                registry {
                    name "Top only"
                    path "/top.json"
                }
            }
            "#,
    )
    .unwrap();

    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    let names: Vec<&str> = config
        .registries
        .custom
        .iter()
        .map(|registry| registry.name.as_str())
        .collect();
    assert_eq!(names, vec!["Shared", "Global only", "Top only"]);
    let shared = config.registries.custom_named("Shared").unwrap();
    assert_eq!(
        shared.url.as_deref(),
        Some("https://top.example.com/provider.json"),
        "the winning layer's definition replaces the same-name registry in place"
    );
    assert!(shared.remote_first);
    assert!(shared.path.is_none());
}

#[test]
fn registries_custom_named_lookup() {
    let mut config = Config::default();
    config.registries.custom.push(CustomRegistry {
        name: "A".to_string(),
        url: Some("https://example.com/a.json".to_string()),
        ..CustomRegistry::default()
    });
    assert!(config.registries.custom_named("A").is_some());
    assert!(config.registries.custom_named("B").is_none());
}

#[test]
fn web_search_absent_by_default() {
    let parsed = config_kdl::from_kdl("").unwrap();
    assert_eq!(parsed.tools.web_search, None);
    // Absent section means the built-in DuckDuckGo Lite backend.
    let effective = parsed.tools.effective_web_search().unwrap();
    assert_eq!(effective.url, DUCKDUCKGO_LITE_URL);
    assert_eq!(effective.kind, WebSearchKind::ToMarkdown);
    assert_eq!(
        effective.params,
        WebSearchParams::default_for(effective.kind)
    );
    assert!(!effective.disabled);
    let text = config_kdl::to_kdl(&Config::default()).unwrap();
    assert!(!text.contains("tools"), "body: {text}");
}

#[test]
fn web_search_ollama_example() {
    let text = r#"
            tools {
                web-search {
                    url "https://ollama.com/api/web_search"
                    type "ollama"

                    headers {
                        Authorization "Bearer $OLLAMA_API_KEY"
                    }

                    params type="body-json" {
                        query as="query"
                    }
                }

                /-web-search {
                    disabled

                    url "https://duckduckgo.com"
                    type "to_markdown"

                    params type="query" {
                        query as="q"
                    }
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let web = parsed
        .tools
        .web_search
        .expect("only one web-search survives");
    assert!(!web.disabled);
    assert_eq!(web.url, "https://ollama.com/api/web_search");
    assert_eq!(web.kind, WebSearchKind::Ollama);
    assert_eq!(
        web.headers.get("Authorization").map(String::as_str),
        Some("Bearer $OLLAMA_API_KEY")
    );
    assert_eq!(web.params.kind, WebSearchParamKind::BodyJson);
    assert_eq!(
        web.params.map.get("query").map(String::as_str),
        Some("query")
    );
}

#[test]
fn web_search_to_markdown_example() {
    let text = r#"
            tools {
                web-search {
                    url "https://html.duckduckgo.com/html/"
                    type "to_markdown"

                    params type="query" {
                        query as="q"
                    }
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let web = parsed.tools.web_search.as_ref().expect("web-search parsed");
    assert_eq!(web.kind, WebSearchKind::ToMarkdown);
    assert_eq!(web.params.kind, WebSearchParamKind::Query);
    assert_eq!(web.params.map.get("query").map(String::as_str), Some("q"));

    let text = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn web_search_params_defaults_per_kind() {
    let parsed = config_kdl::from_kdl(
        r#"
            tools {
                web-search {
                    url "https://ollama.com/api/web_search"
                    type "ollama"
                }
            }
        "#,
    )
    .unwrap();
    let web = parsed.tools.web_search.clone().unwrap();
    assert_eq!(
        web.params,
        WebSearchParams::default_for(WebSearchKind::Ollama)
    );
    assert!(!web.disabled, "on unless `disabled` is present");
    assert!(web.headers.is_empty());

    let parsed = config_kdl::from_kdl(
        r#"
            tools {
                web-search {
                    url "https://html.duckduckgo.com/html/"
                    type "to_markdown"
                }
            }
        "#,
    )
    .unwrap();
    let web = parsed.tools.web_search.clone().unwrap();
    assert_eq!(
        web.params,
        WebSearchParams::default_for(WebSearchKind::ToMarkdown)
    );

    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(!text.contains("params"), "defaults omitted: {text}");
    assert!(!text.contains("disabled"), "off flag omitted: {text}");
}

#[test]
fn web_search_disabled_turns_tool_off() {
    let parsed = config_kdl::from_kdl(
        r#"
            tools {
                web-search {
                    disabled #true
                }
            }
        "#,
    )
    .unwrap();
    let web = parsed.tools.web_search.as_ref().expect("web-search parsed");
    assert!(web.disabled);
    assert_eq!(web.url, DUCKDUCKGO_LITE_URL);
    assert_eq!(web.kind, WebSearchKind::ToMarkdown);
    assert_eq!(parsed.tools.effective_web_search(), None);

    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(text.contains("disabled #true"), "off flag kept: {text}");
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn web_search_duplicate_section_is_an_error() {
    let err = config_kdl::from_kdl(
        r#"
            tools {
                web-search {
                    url "https://a.example"
                    type "ollama"
                }
                web-search {
                    url "https://b.example"
                    type "to_markdown"
                }
            }
        "#,
    )
    .unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert!(parse_err.message.contains("duplicate"), "{parse_err}");
}

#[test]
fn web_search_parse_errors() {
    let cases: &[(&str, &str)] = &[
        (
            "tools { web-search { type \"ollama\" } }",
            "requires a `url`",
        ),
        (
            "tools { web-search { url \"https://a.example\" } }",
            "requires a `type`",
        ),
        (
            "tools { web-search { url \"ftp://a\"; type \"ollama\" } }",
            "must start with http",
        ),
        (
            "tools { web-search { url \"https://a\"; type \"bing\" } }",
            "`ollama` or `to_markdown`",
        ),
        (
            "tools { web-search { url \"https://a\"; type \"ollama\"; params type=\"form\" { query as=\"q\" } } }",
            "`body-json` or `query`",
        ),
        (
            "tools { web-search { url \"https://a\"; type \"ollama\"; params { answer as=\"a\" } } }",
            "only `query`",
        ),
        (
            "tools { web-search { url \"https://a\"; type \"ollama\"; params { query } } }",
            "the remote parameter name",
        ),
        (
            "tools { web-search { url \"https://a\"; type \"ollama\"; headers { \"Bad Header\" \"v\" } } }",
            "header",
        ),
        (
            "tools { web-search { disabled \"yes\" } }",
            "must be a boolean",
        ),
        (
            "tools { web-search { disabled #true #false } }",
            "takes a single argument",
        ),
    ];
    for (text, needle) in cases {
        let err = config_kdl::from_kdl(text).unwrap_err();
        let ConfigError::Parse(parse_err) = err else {
            panic!("expected config parse error for {text}");
        };
        assert!(
            parse_err.message.contains(needle),
            "{needle:?} not in {parse_err}"
        );
    }
}

#[test]
fn web_search_full_config_round_trips() {
    let mut config = Config::default();
    config.tools.web_search = Some(WebSearchConfig {
        disabled: false,
        url: "https://ollama.com/api/web_search".to_string(),
        kind: WebSearchKind::Ollama,
        headers: BTreeMap::from([(
            "Authorization".to_string(),
            "Bearer ${OLLAMA_API_KEY}".to_string(),
        )]),
        params: WebSearchParams {
            kind: WebSearchParamKind::BodyJson,
            map: BTreeMap::from([("query".to_string(), "query".to_string())]),
        },
    });
    let text = config_kdl::to_kdl(&config).unwrap();
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);

    // The built-in DuckDuckGo Lite backend also round trips.
    config.tools.web_search = Some(WebSearchConfig::default());
    let text = config_kdl::to_kdl(&config).unwrap();
    assert_eq!(config_kdl::from_kdl(&text).unwrap(), config);

    config.tools.web_search.as_mut().unwrap().disabled = true;
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("disabled"), "off flag kept: {text}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);
}

#[test]
fn web_search_layer_replaces_wholesale() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(
        &global,
        r#"
            tools {
                web-search {
                    url "https://global.example"
                    type "ollama"
                }
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        &top,
        r#"
            tools {
                web-search {
                    url "https://top.example"
                    type "to_markdown"
                }
            }
        "#,
    )
    .unwrap();
    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    let web = config.tools.web_search.expect("top layer wins");
    assert_eq!(web.url, "https://top.example");
    assert_eq!(web.kind, WebSearchKind::ToMarkdown);
    assert!(!web.disabled, "on unless the top layer disables it");
}

#[test]
fn web_search_layer_can_disable() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(
        &global,
        r#"
            tools {
                web-search {
                    url "https://global.example"
                    type "ollama"
                }
            }
        "#,
    )
    .unwrap();
    std::fs::write(&top, "tools { web-search { disabled #true } }").unwrap();
    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    assert!(
        config
            .tools
            .web_search
            .as_ref()
            .expect("top layer wins")
            .disabled
    );
    assert_eq!(config.tools.effective_web_search(), None);
}

#[test]
fn tool_full_example() {
    let text = r#"
            tools {
                tool name="fetch-json" {
                    description "Fetch a URL and return the JSON body"

                    cmd "curl" "-sS" "{{url}}"
                    input "json"
                    timeout 90

                    params {
                        param "url" type="string" required=#true description="The URL to fetch"
                        param "limit" type="integer" description="Max entries"
                    }

                    envs inherit=#false {
                        env "AUTH" "$AUTH_TOKEN"
                    }
                }

                tool name="ping" {
                    cmd "echo" "pong"
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(parsed.tools.tools.len(), 2);
    let fetch = parsed.tools.tools.get("fetch-json").expect("fetch-json");
    assert_eq!(
        fetch.description.as_deref(),
        Some("Fetch a URL and return the JSON body")
    );
    assert_eq!(fetch.cmd, ["curl", "-sS", "{{url}}"]);
    assert_eq!(fetch.input, Some(ToolInputKind::Json));
    assert_eq!(fetch.timeout_secs, 90);
    let url_param = fetch.params.get("url").expect("url param");
    assert_eq!(url_param.kind, ToolParamKind::String);
    assert!(url_param.required);
    assert_eq!(url_param.description.as_deref(), Some("The URL to fetch"));
    let limit_param = fetch.params.get("limit").expect("limit param");
    assert_eq!(limit_param.kind, ToolParamKind::Integer);
    assert!(!limit_param.required);
    assert_eq!(limit_param.description.as_deref(), Some("Max entries"));
    assert!(!fetch.envs.inherit);
    assert_eq!(
        fetch.envs.entries.get("AUTH").map(String::as_str),
        Some("$AUTH_TOKEN")
    );
    let ping = parsed.tools.tools.get("ping").expect("ping");
    assert_eq!(ping.cmd, ["echo", "pong"]);
    assert_eq!(ping.description, None);
    assert_eq!(ping.input, None);
    assert_eq!(ping.timeout_secs, TOOL_DEFAULT_TIMEOUT_SECS);
    assert!(ping.params.is_empty());
    assert!(ping.envs.inherit, "omitted envs inherit the parent env");
    assert!(ping.envs.entries.is_empty());

    let text = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn tool_to_kdl_omits_defaults() {
    let mut config = Config::default();
    config.tools.tools.insert(
        "ping".to_string(),
        StdioToolConfig {
            cmd: vec!["echo".to_string(), "pong".to_string()],
            ..StdioToolConfig::default()
        },
    );
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("tool name=ping"), "body: {text}");
    assert!(text.contains("cmd echo pong"), "body: {text}");
    assert!(!text.contains("timeout"), "default timeout omitted: {text}");
    assert!(!text.contains("envs"), "default envs omitted: {text}");
    assert!(!text.contains("params"), "absent params omitted: {text}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);
}

#[test]
fn mcp_stdio_and_http_example() {
    let text = r#"
            tools {
                mcp {
                    stdio name="github" {
                        command "npx"
                        args "-y" "@modelcontextprotocol/server-github"

                        envs inherit=#false {
                            env "GITHUB_TOKEN" "$GITHUB_TOKEN"
                        }
                    }

                    http name="deepwiki" {
                        url "https://mcp.deepwiki.com/mcp"

                        headers {
                            Authorization "Bearer $DEEPWIKI_TOKEN"
                        }
                    }
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let stdio = parsed.tools.mcp.stdio.get("github").expect("github");
    assert_eq!(stdio.command, "npx");
    assert_eq!(stdio.args, ["-y", "@modelcontextprotocol/server-github"]);
    assert!(!stdio.envs.inherit);
    assert_eq!(
        stdio.envs.entries.get("GITHUB_TOKEN").map(String::as_str),
        Some("$GITHUB_TOKEN")
    );
    let http = parsed.tools.mcp.http.get("deepwiki").expect("deepwiki");
    assert_eq!(http.url, "https://mcp.deepwiki.com/mcp");
    assert_eq!(
        http.headers.get("Authorization").map(String::as_str),
        Some("Bearer $DEEPWIKI_TOKEN")
    );

    let text = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

/// A minimal `stdio` server entry for the mutation tests below.
fn stdio_server(command: &str) -> McpStdioConfig {
    McpStdioConfig {
        command: command.to_string(),
        args: Vec::new(),
        envs: EnvsConfig::default(),
    }
}

/// A minimal `http` server entry for the mutation tests below.
fn http_server(url: &str) -> McpHttpConfig {
    McpHttpConfig {
        url: url.to_string(),
        headers: BTreeMap::new(),
    }
}

#[test]
fn mcp_servers_lists_both_transports_by_name() {
    let mut mcp = McpConfig::default();
    assert!(mcp.is_empty());
    assert_eq!(mcp.len(), 0);
    assert_eq!(mcp.servers(), Vec::new());

    mcp.insert_stdio("zulu", stdio_server("zulu-mcp"));
    mcp.http
        .insert("alpha".to_string(), http_server("https://example.test/mcp"));

    assert_eq!(mcp.len(), 2);
    assert!(!mcp.is_empty());
    assert_eq!(
        mcp.servers(),
        vec![("alpha", McpTransport::Http), ("zulu", McpTransport::Stdio),]
    );
    assert_eq!(mcp.transport_of("alpha"), Some(McpTransport::Http));
    assert_eq!(mcp.transport_of("zulu"), Some(McpTransport::Stdio));
    assert_eq!(mcp.transport_of("nope"), None);
    assert!(mcp.contains("alpha"));
    assert!(!mcp.contains("nope"));
    assert_eq!(McpTransport::Http.as_str(), "http");
    assert_eq!(McpTransport::Stdio.as_str(), "stdio");
}

#[test]
fn mcp_insert_stdio_replaces_the_same_name() {
    let mut mcp = McpConfig::default();
    assert_eq!(mcp.insert_stdio("srv", stdio_server("one")), None);
    let replaced = mcp.insert_stdio("srv", stdio_server("two"));
    assert_eq!(replaced.map(|server| server.command), Some("one".into()));
    assert_eq!(mcp.stdio["srv"].command, "two");
    assert_eq!(mcp.len(), 1);
}

#[test]
fn mcp_remove_reports_the_transport_and_clears_the_name() {
    let mut mcp = McpConfig::default();
    mcp.stdio
        .insert("child".to_string(), stdio_server("child-mcp"));
    mcp.http.insert(
        "remote".to_string(),
        http_server("https://example.test/mcp"),
    );

    assert_eq!(mcp.remove("child"), Some(McpTransport::Stdio));
    assert_eq!(mcp.remove("remote"), Some(McpTransport::Http));
    assert_eq!(mcp.remove("remote"), None);
    assert!(mcp.is_empty());
}

#[test]
fn mcp_server_and_env_names_are_validated() {
    for name in ["github", "server_1", "a-b", "MCP"] {
        assert!(valid_mcp_server_name(name), "{name} should be valid");
    }
    for name in ["", "bad name", "slash/x", "dot.name"] {
        assert!(!valid_mcp_server_name(name), "{name} should be invalid");
    }
    for name in ["GITHUB_TOKEN", "_x", "a1"] {
        assert!(valid_env_var_name(name), "{name} should be valid");
    }
    for name in ["", "1X", "$VAR", "A-B"] {
        assert!(!valid_env_var_name(name), "{name} should be invalid");
    }
}

#[test]
fn tool_and_mcp_parse_errors() {
    let cases: &[(&str, &str)] = &[
        // tool entries
        (
            "tools { tool { cmd \"echo\" } }",
            "requires a `name` property",
        ),
        (
            "tools { tool name=\"bad name\" { cmd \"echo\" } }",
            "letters, digits",
        ),
        (
            "tools { tool name=\"mcp__x\" { cmd \"echo\" } }",
            "reserved for MCP tools",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\" }; tool name=\"a\" { cmd \"echo\" } }",
            "duplicate",
        ),
        ("tools { tool name=\"a\" }", "requires a `cmd`"),
        (
            "tools { tool name=\"a\" { cmd \"echo\" \"{{url}}\" } }",
            "no `param` named `url`",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; timeout 0 } }",
            "at least one second",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; input \"text\" } }",
            "`input` must be `json`",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; input } }",
            "takes a single string value",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; params { param \"u\" } } }",
            "requires a `type` property",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; params { param \"u\" type=\"list\" } } }",
            "`string`, `integer`",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; params { param \"u\" type=\"string\"; param \"u\" type=\"string\" } } }",
            "duplicate",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo {{u}}\"; params { param \"bad name\" type=\"string\" } } }",
            "must contain only letters",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; params { flag \"x\" } } }",
            "declare parameters with",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; params { param \"u\" type=\"string\" extra=#true } } }",
            "unknown property",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; envs { env \"BAD-NAME\" \"v\" } } }",
            "not a valid environment variable name",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; envs { env \"A\" \"1\"; env \"A\" \"2\" } } }",
            "duplicate",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; envs { env \"A\" \"1\" \"2\" } } }",
            "two string arguments",
        ),
        (
            "tools { tool name=\"a\" { cmd \"echo\"; envs nope=#true { env \"A\" \"1\" } } }",
            "unknown property",
        ),
        // mcp entries
        (
            "tools { mcp { stdio name=\"s\" { } } }",
            "requires a `command`",
        ),
        (
            "tools { mcp { stdio name=\"s\" { command \"npx\" \"-y\" } } }",
            "takes a single argument",
        ),
        (
            "tools { mcp { stdio name=\"s\" { command \"npx\"; envs { env \"A B\" \"v\" } } } }",
            "not a valid environment variable name",
        ),
        ("tools { mcp { http name=\"h\" { } } }", "requires a `url`"),
        (
            "tools { mcp { http name=\"h\" { url \"ftp://x\" } } }",
            "must start with http",
        ),
        (
            "tools { mcp { stdio name=\"s\" { command \"npx\" }; http name=\"s\" { url \"https://x\" } } }",
            "duplicate",
        ),
        (
            "tools { mcp { stdio name=\"s\" { command \"npx\" }; stdio name=\"s\" { command \"npx\" } } }",
            "duplicate",
        ),
        (
            "tools { mcp { stdio name=\"s\" { command \"npx\" }; stdio { command \"npx\" } } }",
            "requires a `name` property",
        ),
        (
            "tools { mcp { http name=\"h\" { url \"https://x\"; headers { Authorization \"a\"; Authorization \"b\" } } } }",
            "duplicate",
        ),
        (
            "tools { mcp { http name=\"h\" { url \"https://x\"; headers { \"Bad Header\" \"a\" } } } }",
            "header",
        ),
    ];
    for (text, needle) in cases {
        let err = config_kdl::from_kdl(text).unwrap_err();
        let ConfigError::Parse(parse_err) = err else {
            panic!("expected config parse error for {text}");
        };
        assert!(
            parse_err.message.contains(needle),
            "{needle:?} not in {parse_err}"
        );
    }
}

#[test]
fn tools_layer_replaces_wholesale() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(
        &global,
        r#"
            tools {
                tool name="global-tool" { cmd "echo" "global" }
                mcp {
                    http name="global-mcp" { url "https://global.example" }
                }
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        &top,
        r#"
            tools {
                tool name="top-tool" { cmd "echo" "top" }
            }
        "#,
    )
    .unwrap();
    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    assert!(config.tools.tools.contains_key("top-tool"));
    assert!(!config.tools.tools.contains_key("global-tool"));
    assert!(config.tools.mcp.is_empty(), "top layer wins wholesale");
}
