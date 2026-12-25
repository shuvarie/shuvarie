use super::*;
use crate::config_kdl;

#[test]
fn permissions_section_absent_is_builtin() {
    let parsed = config_kdl::from_kdl("").unwrap();
    assert_eq!(parsed.permissions, PermissionsConfig::builtin());
    assert_eq!(parsed.permissions.default, Some(Verb::Ask));
    // The metadata allow rules lead, then the working-directory rule.
    assert_eq!(parsed.permissions.paths.rules.len(), 11);
    assert_eq!(parsed.permissions.paths.rules[0].path, WORKSPACE_DIR_NAME);
    assert_eq!(parsed.permissions.paths.rules[1].path, ".agents");
    assert_eq!(parsed.permissions.paths.rules[2].path, ".git");
    for rule in &parsed.permissions.paths.rules[..10] {
        assert_eq!(rule.verb, Verb::Allow);
        assert!(!rule.except_hidden);
        assert_eq!(rule.mode, Mode::Rw);
    }
    let last = parsed.permissions.paths.rules.last().unwrap();
    assert_eq!(last.path, ".");
    assert_eq!(last.verb, Verb::Allow);
    assert!(last.except_hidden);
    assert_eq!(parsed.permissions.shell.rules.len(), 0);
    assert_eq!(parsed.permissions.shell.default, Some(Verb::Allow));
}

#[test]
fn permissions_builtin_round_trips_as_absent() {
    let config = Config::default();
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(!text.contains("permissions"), "builtin omitted: {text}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);
}

#[test]
fn permissions_proposed_example_parses_and_round_trips() {
    let text = r#"
            permissions {
                /-deny-all
                /-ask-all

                paths {
                    ask-all
                    /-deny-all
                    /-allow-all
                    allow except-hidden=#true "."
                    ask ".env"
                    deny exact=#false "~/.ssh"
                }

                shell-patterns {
                    /-allow-all
                    /-deny-all
                    /-ask-all
                    ask "rm"
                    ask pattern="regex" "rm (-rf|-fr|--force --recursive)"
                    deny "sudo"
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let perms = &parsed.permissions;
    assert_eq!(perms.default, None, "no top-level bare verb declared");
    assert_eq!(perms.paths.default, Some(Verb::Ask));
    assert_eq!(perms.paths.rules.len(), 3);
    assert_eq!(perms.paths.rules[0].verb, Verb::Allow);
    assert!(perms.paths.rules[0].except_hidden);
    assert_eq!(perms.paths.rules[0].path, ".");
    assert_eq!(perms.paths.rules[1].verb, Verb::Ask);
    assert_eq!(perms.paths.rules[1].path, ".env");
    assert_eq!(perms.paths.rules[2].verb, Verb::Deny);
    assert_eq!(perms.paths.rules[2].path, "~/.ssh");
    assert!(!perms.paths.rules[2].exact);
    assert_eq!(perms.shell.default, None);
    assert_eq!(perms.shell.rules.len(), 3);
    assert_eq!(perms.shell.rules[0].pattern, "rm");
    assert_eq!(perms.shell.rules[0].kind, ShellPatternKind::Raw);
    assert_eq!(
        perms.shell.rules[1].pattern,
        "rm (-rf|-fr|--force --recursive)"
    );
    assert_eq!(perms.shell.rules[1].kind, ShellPatternKind::Regex);
    assert_eq!(perms.shell.rules[2].pattern, "sudo");

    let text = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn permissions_top_level_verb_and_scope_fallbacks() {
    let text = r#"
            permissions {
                deny-all
                paths {
                    allow-all
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let perms = &parsed.permissions;
    assert_eq!(perms.default, Some(Verb::Deny));
    assert_eq!(perms.paths.default, Some(Verb::Allow));
    assert!(perms.paths.rules.is_empty());
    assert!(perms.shell.rules.is_empty());
    assert_eq!(perms.shell.default, None, "shell inherits the top verb");

    let out = config_kdl::to_kdl(&parsed).unwrap();
    assert!(out.contains("deny-all"), "{out}");
    assert!(out.contains("allow-all"), "{out}");
    assert!(out.contains("paths"), "{out}");
    assert!(
        !out.contains("shell-patterns"),
        "empty scope omitted: {out}"
    );
}

#[test]
fn permissions_parse_errors() {
    let cases: &[(&str, &str)] = &[
        ("permissions { allow-all; deny-all }", "duplicate"),
        ("permissions { paths { allow-all; ask-all } }", "duplicate"),
        ("permissions { nonsense }", "unknown node"),
        ("permissions { paths { nonsense } }", "unknown node"),
        (
            "permissions { paths { deny exact=5 \"x\" } }",
            "must be a boolean",
        ),
        (
            "permissions { paths { deny wat=#true \"x\" } }",
            "unknown property",
        ),
        (
            "permissions { shell-patterns { deny pattern=\"bogus\" \"x\" } }",
            "`raw` or `regex`",
        ),
        (
            "permissions { paths { deny } }",
            "requires at least one path",
        ),
        (
            "permissions { paths { allow 1 2 } }",
            "list of string arguments",
        ),
        (
            "permissions { paths { allow \"a\" { nested } } }",
            "takes no children",
        ),
        (
            "permissions { shell-patterns { ask } }",
            "requires at least one pattern",
        ),
        ("permissions { allow-all \"junk\" }", "takes no arguments"),
        (
            "permissions { paths { allow-all { nested } } }",
            "takes no children",
        ),
        (
            "permissions { paths { deny mode=\"ro\" \"x\" } }",
            "only valid on `allow`",
        ),
        (
            "permissions { paths { ask mode=\"rw\" \"x\" } }",
            "only valid on `allow`",
        ),
        (
            "permissions { paths { allow mode=\"bogus\" \"x\" } }",
            "`ro` or `rw`",
        ),
        (
            "permissions { shell-patterns { ask mode=\"ro\" \"x\" } }",
            "unknown property",
        ),
        (
            "permissions { shell-patterns { deny interrupt=#true \"x\" } }",
            "unknown property",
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
fn permissions_multi_argument_rules_expand_in_order() {
    let text = r#"
            permissions {
                paths {
                    allow except-hidden=#true "." "../some_dir" "/some/other/dir"
                    ask ".env" "~/.ssh"
                }

                shell-patterns {
                    deny pattern="regex" "rm (-rf|-fr)" "git push --force"
                    ask "rm" "sudo"
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let perms = &parsed.permissions;
    assert_eq!(perms.paths.rules.len(), 5);
    assert_eq!(perms.paths.rules[0].path, ".");
    assert_eq!(perms.paths.rules[1].path, "../some_dir");
    assert_eq!(perms.paths.rules[2].path, "/some/other/dir");
    for rule in &perms.paths.rules[..3] {
        assert_eq!(rule.verb, Verb::Allow);
        assert!(rule.except_hidden);
        assert!(!rule.exact);
    }
    for rule in &perms.paths.rules[3..] {
        assert_eq!(rule.verb, Verb::Ask);
        assert!(!rule.except_hidden);
    }
    assert_eq!(perms.shell.rules.len(), 4);
    for rule in &perms.shell.rules[..2] {
        assert_eq!(rule.verb, Verb::Deny);
        assert_eq!(rule.kind, ShellPatternKind::Regex);
    }
    assert_eq!(perms.shell.rules[0].pattern, "rm (-rf|-fr)");
    assert_eq!(perms.shell.rules[1].pattern, "git push --force");
    for rule in &perms.shell.rules[2..] {
        assert_eq!(rule.verb, Verb::Ask);
        assert_eq!(rule.kind, ShellPatternKind::Raw);
    }
    assert_eq!(perms.shell.rules[2].pattern, "rm");
    assert_eq!(perms.shell.rules[3].pattern, "sudo");

    let text = config_kdl::to_kdl(&parsed).unwrap();
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn permissions_mode_parses_defaults_and_round_trips() {
    let text = r#"
            permissions {
                paths {
                    allow mode="ro" "~/.ssh"
                    allow mode="rw" "a"
                    allow "b"
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let rules = &parsed.permissions.paths.rules;
    assert_eq!(rules.len(), 3);
    assert_eq!(rules[0].mode, Mode::Ro);
    assert_eq!(rules[1].mode, Mode::Rw, "explicit rw");
    assert_eq!(rules[2].mode, Mode::Rw, "omitted mode defaults to rw");

    let out = config_kdl::to_kdl(&parsed).unwrap();
    assert!(out.contains("allow mode=ro \"~/.ssh\""), "ro kept: {out}");
    assert_eq!(out.matches("mode=").count(), 1, "rw omitted: {out}");
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn permissions_mode_splits_serializer_groups() {
    let text = r#"
            permissions {
                paths {
                    allow mode="ro" "a" "b"
                    allow "c"
                    allow mode="ro" "d"
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let out = config_kdl::to_kdl(&parsed).unwrap();
    assert!(out.contains("allow mode=ro a b"), "ro run grouped: {out}");
    assert!(out.contains("allow c"), "rw stays its own node: {out}");
    assert!(out.contains("allow mode=ro d"), "ro run split: {out}");
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn permissions_serializer_groups_consecutive_rules() {
    let text = r#"
            permissions {
                paths {
                    allow "a" "b"
                    ask "c"
                    ask ".env" "d"
                    allow "f"
                    allow "g"
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    let out = config_kdl::to_kdl(&parsed).unwrap();
    assert!(out.contains("allow a b"), "grouped run: {out}");
    assert!(out.contains("ask c .env d"), "mixed quoting: {out}");
    assert!(
        out.contains("allow f g"),
        "second run stays separate: {out}"
    );
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn permissions_layers_stack_rules_most_specific_first() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(
        &global,
        "permissions { paths { allow except-hidden=#true \".\" } }",
    )
    .unwrap();
    std::fs::write(&top, "permissions { paths { deny \"secrets/\" } }").unwrap();
    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    let perms = &config.permissions;
    assert_eq!(perms.default, Some(Verb::Ask), "builtin verb survives");
    let paths: Vec<(Verb, &str)> = perms
        .paths
        .rules
        .iter()
        .map(|rule| (rule.verb, rule.path.as_str()))
        .collect();
    let builtin = PermissionsConfig::builtin();
    let mut expected = vec![(Verb::Deny, "secrets/"), (Verb::Allow, ".")];
    expected.extend(
        builtin
            .paths
            .rules
            .iter()
            .map(|rule| (rule.verb, rule.path.as_str())),
    );
    assert_eq!(
        paths, expected,
        "local rules first, global second, builtin deepest"
    );
    assert_eq!(perms.paths.default, None);
    assert_eq!(perms.shell.default, Some(Verb::Allow));
}

#[test]
fn permissions_local_section_follows_global_rules() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(
        &global,
        "permissions { paths { allow except-hidden=#true \".\" } }",
    )
    .unwrap();
    std::fs::write(&top, "permissions { ask-all }").unwrap();
    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    let perms = &config.permissions;
    assert_eq!(perms.default, Some(Verb::Ask));
    let paths: Vec<(Verb, &str)> = perms
        .paths
        .rules
        .iter()
        .map(|rule| (rule.verb, rule.path.as_str()))
        .collect();
    let builtin = PermissionsConfig::builtin();
    let mut expected = vec![(Verb::Allow, ".")];
    expected.extend(
        builtin
            .paths
            .rules
            .iter()
            .map(|rule| (rule.verb, rule.path.as_str())),
    );
    assert_eq!(
        paths, expected,
        "the global allow rules survive a local section without rules"
    );
    assert_eq!(perms.shell.default, Some(Verb::Allow));
}

#[test]
fn permissions_local_rules_keep_the_builtin_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(&top, "permissions { paths { deny \"secrets/\" } }").unwrap();
    let config = Config::load_chain(&[(top, true)]).unwrap();
    let paths: Vec<(Verb, &str)> = config
        .permissions
        .paths
        .rules
        .iter()
        .map(|rule| (rule.verb, rule.path.as_str()))
        .collect();
    let builtin = PermissionsConfig::builtin();
    let mut expected = vec![(Verb::Deny, "secrets/")];
    expected.extend(
        builtin
            .paths
            .rules
            .iter()
            .map(|rule| (rule.verb, rule.path.as_str())),
    );
    assert_eq!(
        paths, expected,
        "the builtin rules stay beneath the local rules"
    );
    assert_eq!(config.permissions.shell.default, Some(Verb::Allow));
}

#[test]
fn permissions_verbs_take_the_most_specific_layer() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(&global, "permissions { paths { allow-all } }").unwrap();
    std::fs::write(&top, "permissions { paths { ask \"x\" } }").unwrap();
    let config = Config::load_chain(&[(top.clone(), true), (global.clone(), false)]).unwrap();
    assert_eq!(
        config.permissions.paths.default,
        Some(Verb::Allow),
        "the top file set no bare verb, the global one survives"
    );
    assert_eq!(
        config.permissions.paths.rules.len(),
        1 + PermissionsConfig::builtin().paths.rules.len()
    );

    std::fs::write(&top, "permissions { paths { ask-all } }").unwrap();
    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    assert_eq!(
        config.permissions.paths.default,
        Some(Verb::Ask),
        "the top file's bare verb wins"
    );
}
