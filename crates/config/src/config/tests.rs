use super::*;
use crate::config_kdl;

#[test]
fn defaults_round_trip() {
    let config = Config::default();
    let text = config_kdl::to_kdl(&config).unwrap();
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(config, parsed);
}

#[test]
fn default_providers_section_round_trips() {
    let text = r#"
            default-providers {
                use id="openai-1"
                use id="anthropic-2"
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(
        parsed.default_providers.use_ids,
        vec!["openai-1".to_string(), "anthropic-2".to_string()]
    );

    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(text.contains("default-providers"), "must serialize: {text}");
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn default_providers_absent_is_default() {
    let parsed = config_kdl::from_kdl("ui { frame-rate 30 }").unwrap();
    assert!(parsed.default_providers.use_ids.is_empty());
}

#[test]
fn default_providers_requires_id_property() {
    let err = config_kdl::from_kdl("default-providers { use \"x\" }").unwrap_err();
    assert!(err.to_string().contains("`id`"), "{err}");
    let err = config_kdl::from_kdl("default-providers { use }").unwrap_err();
    assert!(err.to_string().contains("`id`"), "{err}");
    let err = config_kdl::from_kdl("default-providers { other }").unwrap_err();
    assert!(err.to_string().contains("unknown node"), "{err}");
}

#[test]
fn default_providers_section_overrides_wholesale() {
    let global = r#"
            default-providers {
                use id="global-1"
            }
        "#;
    let local = r#"
            default-providers {
                use id="local-1"
            }
        "#;
    let mut config = config_kdl::from_kdl(global).unwrap();
    let layer = parse_layer(local).unwrap();
    merge_layer(&mut config, &layer);
    assert_eq!(
        config.default_providers.use_ids,
        vec!["local-1".to_string()]
    );
}

#[test]
fn empty_file_is_all_defaults() {
    let parsed = config_kdl::from_kdl("").unwrap();
    assert_eq!(parsed, Config::default());
}

#[test]
fn retry_config_defaults_to_ten() {
    let parsed = config_kdl::from_kdl("").unwrap();
    assert_eq!(parsed.retry.max_retries, 10);
}

#[test]
fn retry_config_explicit_value() {
    let text = r#"
            retry {
                max-retries 3
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(parsed.retry.max_retries, 3);
}

#[test]
fn retry_config_zero_round_trips() {
    let mut config = Config::default();
    config.retry.max_retries = 0;
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("max-retries 0"), "0 must serialize: {text}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);
}

#[test]
fn db_section_defaults() {
    let parsed = config_kdl::from_kdl("ui { frame-rate 30 }").unwrap();
    assert_eq!(parsed.db, DbConfig::default());
    assert!(!parsed.db.global_store);

    let parsed = config_kdl::from_kdl("db {}").unwrap();
    assert_eq!(parsed.db, DbConfig::default());
}

#[test]
fn db_global_store_parses_positional_bool() {
    let parsed = config_kdl::from_kdl("db { global-store #true }").unwrap();
    assert!(parsed.db.global_store);

    let parsed = config_kdl::from_kdl("db { global-store #false }").unwrap();
    assert!(!parsed.db.global_store);

    assert!(config_kdl::from_kdl("db { global-store \"yes\" }").is_err());
}

#[test]
fn db_global_store_round_trips() {
    let mut config = Config::default();
    config.db.global_store = true;
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(
        text.contains("global-store #true"),
        "must serialize: {text}"
    );
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);

    // The default shape omits the section entirely.
    let text = config_kdl::to_kdl(&Config::default()).unwrap();
    assert!(!text.contains("db"), "default config must omit db: {text}");
}

#[test]
fn db_global_store_duplicate_errors() {
    assert!(config_kdl::from_kdl("db { global-store #true global-store #false }").is_err());
}

#[test]
fn db_section_wins_wholesale_across_chain() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let local = dir.path().join("shuvarie.kdl");
    std::fs::write(&global, "db { global-store #true }").unwrap();
    std::fs::write(&local, "db { global-store #false }").unwrap();

    let config = Config::load_chain(&[(local, true), (global, false)]).unwrap();
    assert!(
        !config.db.global_store,
        "the higher-priority layer wins the whole section"
    );
}

#[test]
fn partial_file_fills_defaults() {
    let text = r#"
            ui {
                frame-rate 30
            }
            skills {
                disabled #true
                dirs "a" "b"
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(parsed.ui.frame_rate, 30);
    assert!(parsed.skills.disabled);
    assert_eq!(parsed.skills.dirs, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(parsed.embedding, EmbeddingConfig::default());
    assert_eq!(parsed.context, ContextConfig::default());
    assert_eq!(parsed.lsp, LspConfigRepr::default());
}

#[test]
fn shell_path_round_trips() {
    let text = r#"
            shell {
                path "/usr/bin/zsh"
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(parsed.shell.path.as_deref(), Some("/usr/bin/zsh"));

    let text = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn shell_section_absent_is_none() {
    let parsed = config_kdl::from_kdl("ui { frame-rate 30 }").unwrap();
    assert_eq!(parsed.shell, ShellConfig::default());
    assert_eq!(parsed.shell.path, None);
}

#[test]
fn disabled_args_round_trip() {
    let text = r#"
            embedding {
                disabled #true
                provider "openai"
                dimensions 1536
            }
                        context {
                                disabled #true
                                reserved 5000
                                keep-recent-tokens 10000
                                tool-output-max-chars 1000
                                fallback-context-length 64000
                        }
                "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert!(parsed.embedding.disabled);
    assert_eq!(parsed.embedding.provider.as_deref(), Some("openai"));
    assert_eq!(parsed.embedding.dimensions, Some(1536));
    assert!(parsed.context.disabled);
    assert_eq!(parsed.context.reserved, 5000);
    assert_eq!(parsed.context.keep_recent_tokens, 10_000);
    assert_eq!(parsed.context.tool_output_max_chars, 1000);
    assert_eq!(parsed.context.fallback_context_length, 64_000);

    let text = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

/// The two keys compaction added round-trip: a `#false` prune and an explicit
/// spill directory survive being written and read again.
#[test]
fn the_compaction_keys_round_trip() {
    let text = r#"
            context {
                prune-tool-results #false
                transcript-dir "/mnt/big"
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert!(!parsed.context.prune_tool_results);
    assert_eq!(parsed.context.transcript_dir.as_deref(), Some("/mnt/big"));

    let written = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&written).unwrap();
    assert!(!reparsed.context.prune_tool_results);
    assert_eq!(reparsed.context.transcript_dir.as_deref(), Some("/mnt/big"));
    assert_eq!(parsed, reparsed);

    // The defaults write nothing: an unset spill is the data directory, and
    // a default prune is on.
    let defaults = config_kdl::to_kdl(&Config::default()).unwrap();
    assert!(!defaults.contains("transcript-dir"), "{defaults}");
    assert!(!defaults.contains("prune-tool-results"), "{defaults}");
}

#[test]
fn lsp_servers_layout() {
    let text = r#"
            lsp {
                disabled #true
                servers {
                    rust {
                        command "rust-analyzer"
                        extensions ".rs"
                        no-auto-start #true
                        root-markers "Cargo.toml"
                    }
                    zig {
                        command "zls"
                    }
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert!(parsed.lsp.disabled);
    let rust = parsed.lsp.servers.get("rust").expect("rust server");
    assert_eq!(rust.command, vec!["rust-analyzer".to_string()]);
    assert_eq!(rust.extensions, vec![".rs".to_string()]);
    assert!(rust.no_auto_start);
    assert_eq!(rust.root_markers, vec!["Cargo.toml".to_string()]);
    let zig = parsed.lsp.servers.get("zig").expect("zig server");
    assert_eq!(zig.command, vec!["zls".to_string()]);
    assert!(!zig.no_auto_start);

    let text = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn bare_toggle_nodes_are_inert() {
    let text = r#"
            embedding {
                disabled
            }
            agent
            shell
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert!(
        !parsed.embedding.disabled,
        "the bare form keeps the default (enabled)"
    );
    assert_eq!(parsed.agent, AgentConfig::default());
    assert_eq!(parsed.shell, ShellConfig::default());
}

#[test]
fn toggle_node_semantics() {
    // The optional argument is the verb's truth value: `disabled <b>`
    // sets the flag to `b`, `enabled <b>` to `!b`.
    let flag = |text: &str| config_kdl::from_kdl(text).unwrap().embedding.disabled;
    assert!(flag("embedding { disabled #true }"));
    assert!(!flag("embedding { disabled #false }"));
    assert!(!flag("embedding { enabled #true }"));
    assert!(flag("embedding { enabled #false }"));
}

#[test]
fn toggle_node_argument_validation() {
    let err = config_kdl::from_kdl("embedding {\n    disabled #true #false\n}").unwrap_err();
    assert!(err.to_string().contains("takes a single argument"), "{err}");
    for text in [
        "embedding {\n    disabled \"yes\"\n}",
        "embedding {\n    enabled 1\n}",
    ] {
        let err = config_kdl::from_kdl(text).unwrap_err();
        assert!(
            err.to_string().contains("must be a boolean"),
            "{text}\n{err}"
        );
    }
    let err = config_kdl::from_kdl("embedding {\n    disabled flag=#true\n}").unwrap_err();
    assert!(err.to_string().contains("takes no properties"), "{err}");
    let err = config_kdl::from_kdl("embedding {\n    disabled { x }\n}").unwrap_err();
    assert!(err.to_string().contains("takes no children"), "{err}");
}

#[test]
fn duplicate_field_is_an_error() {
    let text = r#"
            ui {
                frame-rate 30
                frame-rate 60
            }
        "#;
    let err = config_kdl::from_kdl(text).unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert!(parse_err.message.contains("duplicate"), "{parse_err}");
}

#[test]
fn out_of_range_integer_is_an_error() {
    let text = "ui {\n    frame-rate 99999999999\n}";
    let err = config_kdl::from_kdl(text).unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert_eq!(parse_err.line, 2);
    assert!(parse_err.message.contains("out of range"), "{parse_err}");
}

#[test]
fn invalid_sidebar_value_is_an_error() {
    let text = "ui {\n    sidebar sideways\n}";
    let err = config_kdl::from_kdl(text).unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert_eq!(parse_err.line, 2);
    assert!(parse_err.message.contains("`sidebar`"), "{parse_err}");
}

#[test]
fn unknown_fields_ignored() {
    let text = r#"
            ui {
                frame-rate 30
                bogus 1
            }
            unknown-section {
                whatever #true
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert_eq!(parsed.ui.frame_rate, 30);
    assert_eq!(parsed.agent, AgentConfig::default());
}

#[test]
fn type_error_surfaced_with_location() {
    let text = "ui {\n    frame-rate \"sixty\"\n}";
    let err = config_kdl::from_kdl(text).unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert_eq!(parse_err.line, 2);
}

#[test]
fn save_and_reload_via_temp_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.kdl");
    let mut config = Config::default();
    config.ui.frame_rate = 120;
    config.agent.max_turns = 8;
    config.skills.dirs = vec!["/tmp/skills".to_string()];
    config.lsp.disabled = true;
    config.save_to(&path).unwrap();
    let loaded = Config::load_from(&path).unwrap();
    assert_eq!(config, loaded);
}

#[test]
fn assisted_by_format_parses_and_round_trips() {
    let template = r#"Assisted-By: {{ agent }}:{{ codes | join(", ") }}"#;
    let text = format!("assisted-by {{\n    format {template:?}\n}}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed.assisted_by.format.as_deref(), Some(template));

    let saved = config_kdl::to_kdl(&parsed).unwrap();
    assert!(saved.contains("assisted-by"), "must serialize: {saved}");
    assert!(
        saved.contains("format"),
        "the format node must serialize: {saved}"
    );
    assert_eq!(config_kdl::from_kdl(&saved).unwrap(), parsed);
}

#[test]
fn assisted_by_absent_is_default_and_writes_nothing() {
    let parsed = config_kdl::from_kdl("ui { frame-rate 30 }").unwrap();
    assert_eq!(parsed.assisted_by, AssistedByConfig::default());
    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(!text.contains("assisted-by"), "{text}");
}

#[test]
fn assisted_by_rejects_malformed_templates_and_shapes() {
    for text in [
        r#"assisted-by { format "{{ agent" }"#,
        r#"assisted-by { format "{{ modle }}" }"#,
        r#"assisted-by { format "" }"#,
        r#"assisted-by { format "x" "y" }"#,
        r#"assisted-by "x""#,
    ] {
        let err = config_kdl::from_kdl(text).unwrap_err();
        assert!(
            err.to_string().contains("assisted-by") || err.to_string().contains("format"),
            "{text}: {err}"
        );
    }
}

#[test]
fn assisted_by_section_overrides_wholesale() {
    let global = r#"assisted-by { format "{{ agent }}" }"#;
    let local = "assisted-by { }";
    let mut config = config_kdl::from_kdl(global).unwrap();
    assert!(config.assisted_by.format.is_some());
    let layer = parse_layer(local).unwrap();
    merge_layer(&mut config, &layer);
    assert_eq!(config.assisted_by, AssistedByConfig::default());
}

#[test]
fn local_config_candidates_paths() {
    let candidates = Config::local_config_candidates(std::path::Path::new("/proj"));
    assert_eq!(
        candidates[0],
        PathBuf::from(format!("/proj/{LOCAL_CONFIG_FILE_NAME}"))
    );
    assert_eq!(
        candidates[1],
        PathBuf::from(format!("/proj/{WORKSPACE_DIR_NAME}/config.kdl"))
    );
}
