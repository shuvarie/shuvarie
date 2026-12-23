use super::*;

#[test]
fn chain_merges_by_section() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let inner_dir = dir.path().join(".shuvarie");
    std::fs::create_dir_all(&inner_dir).unwrap();
    let inner = inner_dir.join("config.kdl");
    let top = dir.path().join("shuvarie.kdl");

    std::fs::write(
        &global,
        r#"
            agent {
                max-turns 4
            }
            skills {
                disabled
                dirs "g"
            }
            "#,
    )
    .unwrap();
    std::fs::write(
        &inner,
        r#"
            skills {
                dirs "inner"
            }
            context {
                reserved 9999
            }
            "#,
    )
    .unwrap();
    std::fs::write(
        &top,
        r#"
            ui {
                frame-rate 90
            }
            context {
                reserved 111
            }
            "#,
    )
    .unwrap();

    let config = Config::load_chain(&[(top, true), (inner, true), (global, false)]).unwrap();
    assert_eq!(config.ui.frame_rate, 90);
    assert_eq!(
        config.context.reserved, 111,
        "higher layer wins the section"
    );
    assert!(
        !config.skills.disabled,
        "whole skills section from the winning layer"
    );
    assert_eq!(config.skills.dirs, vec!["inner".to_string()]);
    assert_eq!(
        config.agent.max_turns, 4,
        "section only global defines survives"
    );
    assert_eq!(config.embedding, EmbeddingConfig::default());
}

#[test]
fn chain_local_section_overrides_global() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let local = dir.path().join("shuvarie.kdl");
    std::fs::write(&global, "ui { frame-rate 30 }\nretry { max-retries 3 }").unwrap();
    std::fs::write(&local, "ui { frame-rate 90 }").unwrap();

    // The chain is highest priority first, as `Config::load` builds it.
    let config = Config::load_chain(&[(local, true), (global, false)]).unwrap();
    assert_eq!(
        config.ui.frame_rate, 90,
        "the local layer wins the ui section it defines"
    );
    assert_eq!(
        config.retry.max_retries, 3,
        "a section only the global layer defines survives"
    );
}

#[test]
fn chain_lsp_servers_merge_keywise() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");

    std::fs::write(
        &global,
        r#"
            lsp {
                servers {
                    rust {
                        command "rust-analyzer"
                        extensions ".rs"
                    }
                    zig {
                        command "zls"
                    }
                }
            }
            "#,
    )
    .unwrap();
    std::fs::write(
        &top,
        r#"
            lsp {
                disabled #true
                servers {
                    rust {
                        command "/custom/rust-analyzer"
                    }
                    go {
                        command "gopls"
                    }
                }
            }
            "#,
    )
    .unwrap();

    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    assert!(
        config.lsp.disabled,
        "whole-section flag comes from the top file"
    );
    let rust = config.lsp.servers.get("rust").unwrap();
    assert_eq!(rust.command, vec!["/custom/rust-analyzer".to_string()]);
    assert!(
        rust.extensions.is_empty(),
        "spec replaced wholesale per language"
    );
    assert_eq!(
        config.lsp.servers.get("zig").unwrap().command,
        vec!["zls".to_string()],
        "unmentioned servers survive the merge"
    );
    assert_eq!(config.lsp.servers.len(), 3);
}

#[test]
fn chain_missing_files_fall_through() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    std::fs::write(&global, "ui { frame-rate 24 }").unwrap();

    let config =
        Config::load_chain(&[(dir.path().join("shuvarie.kdl"), true), (global, false)]).unwrap();
    assert_eq!(config.ui.frame_rate, 24);
}

#[test]
fn chain_no_files_is_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let paths = vec![
        (dir.path().join("shuvarie.kdl"), true),
        (dir.path().join(".shuvarie/config.kdl"), true),
        (dir.path().join("global.kdl"), false),
    ];
    assert_eq!(Config::load_chain(&paths).unwrap(), Config::default());
}

#[test]
fn chain_parse_error_propagates() {
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(&top, "ui {\n    frame-rate \"sixty\"\n}").unwrap();

    let err = Config::load_chain(&[(top, true)]).unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert_eq!(parse_err.line, 2);
}

#[test]
fn trusted_chain_paths_skip_workspace_layers_when_configs_denied() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let global = cwd.join("global.kdl");

    let paths = Config::trusted_chain_paths(
        cwd,
        &TrustGrants::from_categories([Category::Skills]),
        &global,
    );
    assert_eq!(paths, vec![(global.clone(), false)]);

    let paths = Config::trusted_chain_paths(cwd, &TrustGrants::all(), &global);
    assert_eq!(
        paths,
        Config::local_config_candidates(cwd)
            .into_iter()
            .map(|path| (path, true))
            .chain([(global, false)])
            .collect::<Vec<_>>()
    );
}

#[test]
fn load_explicit_missing_file_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nope.kdl");

    let err = Config::load_explicit(&path).unwrap_err();
    let ConfigError::Io(io_err) = &err else {
        panic!("expected config io error");
    };
    assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
    assert!(err.to_string().contains("nope.kdl"), "error names the file");
}

#[test]
fn load_explicit_uses_only_the_given_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("project.kdl");
    std::fs::write(
        &path,
        r#"
            ui {
                frame-rate 17
            }
            "#,
    )
    .unwrap();

    let config = Config::load_explicit(&path).unwrap();
    assert_eq!(config.ui.frame_rate, 17);
    assert_eq!(config.embedding, EmbeddingConfig::default());
    assert_eq!(config.agent, AgentConfig::default());
}

#[test]
fn load_explicit_parse_error_surfaced_with_location() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.kdl");
    std::fs::write(&path, "ui {\n    frame-rate \"sixty\"\n}").unwrap();

    let err = Config::load_explicit(&path).unwrap_err();
    let ConfigError::Parse(parse_err) = err else {
        panic!("expected config parse error");
    };
    assert_eq!(parse_err.line, 2);
}
