use super::*;
use crate::config_kdl;
use crate::layer::*;
use crate::paths::global_dir_lock;

fn scenes(text: &str) -> ScenesConfig {
    config_kdl::from_kdl(text).unwrap().scenes
}

fn config_with_scenes(sc: ScenesConfig) -> Config {
    Config {
        scenes: sc,
        ..Config::default()
    }
}

fn scene_example() -> &'static str {
    r#"
            scenes {
                default "Plan"
                scene name="Plan" {
                    description "Plan before acting"
                    subagents {
                        disabled #true
                        editor {
                            system-prompts {
                                prelude """
You are a helpful editor, working on the manuscript.
You polish prose before publishing.
"""
                                interlude """
Now we're in Plan mode: plan first, no edits.
"""
                            }
                            thinking #false
                            tools {
                                enable-all
                                tool "edit_file" {
                                    disabled #true
                                }
                            }
                        }
                    }
                    system-prompts {
                        prelude """
You are a helpful tool, working in Plan mode.
You plan before acting.
"""
                        interlude """
Now we're in Plan mode: plan first, no edits.
"""
                        before-each {
                            user-prompt "before user"
                            assistant-prompt "before assistant"
                            turn "before turn"
                        }
                        after-each {
                            turn "after turn"
                        }
                    }
                    thinking #false
                    tools {
                        disable-all
                        tool "write_file" "edit_file" {
                            disabled #true
                            ask #false
                        }
                        tool "run_shell" {
                            ask #true
                        }
                    }
                }
                scene name="Build" {
                    tools {
                        tool "run_shell" {
                            disabled #true
                        }
                    }
                }
            }
        "#
}

#[test]
fn scenes_absent_by_default() {
    let parsed = config_kdl::from_kdl("ui { frame-rate 30 }").unwrap();
    assert_eq!(parsed.scenes, ScenesConfig::default());
    assert_eq!(parsed.scenes.default, None);
    assert!(parsed.scenes.scenes.is_empty());
    assert!(
        !config_kdl::to_kdl(&Config::default())
            .unwrap()
            .contains("scenes")
    );
}

#[test]
fn scenes_full_example_parses() {
    let parsed = scenes(scene_example());
    assert_eq!(parsed.default.as_deref(), Some("Plan"));
    assert_eq!(parsed.scenes.len(), 2);

    let plan = parsed.scene("Plan").unwrap();
    assert_eq!(plan.description.as_deref(), Some("Plan before acting"));
    assert!(plan.subagents.disabled);
    assert_eq!(plan.subagents.workers.len(), 1, "workers key by node name");
    let editor = plan.subagents.workers.get("editor").unwrap();
    assert_eq!(
        editor.system_prompts.prelude.as_deref(),
        Some(
            "You are a helpful editor, working on the manuscript.\nYou polish prose before publishing."
        )
    );
    assert_eq!(
        editor.system_prompts.interlude.as_deref(),
        Some("Now we're in Plan mode: plan first, no edits.")
    );
    assert_eq!(editor.thinking, Some(false));
    assert_eq!(editor.tools.verb, Some(SceneToolVerb::EnableAll));
    assert_eq!(
        editor.tools.tools.get("edit_file").map(|t| t.disabled),
        Some(Some(true))
    );
    assert_eq!(
        plan.system_prompts.prelude.as_deref(),
        Some("You are a helpful tool, working in Plan mode.\nYou plan before acting.")
    );
    assert_eq!(
        plan.system_prompts.interlude.as_deref(),
        Some("Now we're in Plan mode: plan first, no edits.")
    );
    let before = plan.system_prompts.before_each.as_ref().unwrap();
    assert_eq!(before.user_prompt.as_deref(), Some("before user"));
    assert_eq!(before.assistant_prompt.as_deref(), Some("before assistant"));
    assert_eq!(before.turn.as_deref(), Some("before turn"));
    let after = plan.system_prompts.after_each.as_ref().unwrap();
    assert_eq!(after.turn.as_deref(), Some("after turn"));
    assert_eq!(after.user_prompt, None);
    assert_eq!(plan.thinking, Some(false));
    assert_eq!(plan.tools.verb, Some(SceneToolVerb::DisableAll));
    let write = plan.tools.tools.get("write_file").unwrap();
    assert_eq!(write.disabled, Some(true));
    assert_eq!(write.ask, Some(false));
    assert_eq!(
        plan.tools.tools.get("edit_file").map(|t| t.ask),
        Some(Some(false))
    );
    assert_eq!(
        plan.tools.tools.get("run_shell").map(|t| t.ask),
        Some(Some(true))
    );

    let build = parsed.scene("Build").unwrap();
    assert_eq!(
        build.tools.tools.get("run_shell").map(|t| t.disabled),
        Some(Some(true))
    );
}

#[test]
fn scenes_round_trip_with_multiline_prompts() {
    let parsed = scenes(scene_example());
    let out = config_kdl::to_kdl(&config_with_scenes(parsed.clone())).unwrap();
    assert!(out.contains("\"\"\""), "multiline prompts stay raw: {out}");
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed.scenes);
}

#[test]
fn scenes_bare_scene_stays_declared() {
    let parsed = scenes(r#"scenes { scene name="Only" }"#);
    assert!(parsed.scene("Only").unwrap().is_default());
    let out = config_kdl::to_kdl(&config_with_scenes(parsed.clone())).unwrap();
    assert!(out.contains("scene name=Only"), "body: {out}");
    assert_eq!(config_kdl::from_kdl(&out).unwrap().scenes, parsed);
}

#[test]
fn tool_override_enabled_re_enables() {
    // The re-enable form finally exists in config: under `disable-all`
    // only tools explicitly enabled survive, and `enabled #true` (or
    // `disabled #false`) spells that override.
    let parsed = scenes(
        r#"
            scenes {
                scene name="Lean" {
                    tools {
                        disable-all
                        tool "read_file" {
                            enabled #true
                        }
                        tool "run_shell" {
                            disabled #false
                            ask #true
                        }
                    }
                }
            }
        "#,
    );
    let lean = parsed.scene("Lean").unwrap();
    let read = lean.tools.tools.get("read_file").unwrap();
    assert_eq!(read.disabled, Some(false), "`enabled #true` re-enables");
    let shell = lean.tools.tools.get("run_shell").unwrap();
    assert_eq!(shell.disabled, Some(false));
    assert_eq!(shell.ask, Some(true));

    // `Some(false)` serializes as `enabled #true` and round trips.
    let out = config_kdl::to_kdl(&config_with_scenes(parsed.clone())).unwrap();
    assert!(out.contains("enabled #true"), "body: {out}");
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed.scenes);

    // The bare toggle forms specify nothing, so an override still needs
    // an explicit argument (or `ask`).
    for text in [
        "scenes { scene name=\"A\" { tools { tool \"x\" { disabled } } } }",
        "scenes { scene name=\"A\" { tools { tool \"x\" { enabled } } } }",
    ] {
        let err = config_kdl::from_kdl(text).unwrap_err();
        assert!(
            err.to_string().contains("requires `disabled` or `ask`"),
            "{text}\n{err}"
        );
    }
}

#[test]
fn scenes_default_round_trips() {
    let parsed = scenes(r#"scenes { default "Build" }"#);
    assert_eq!(parsed.default.as_deref(), Some("Build"));
    let out = config_kdl::to_kdl(&config_with_scenes(parsed)).unwrap();
    assert!(out.contains("default Build"), "body: {out}");
}

#[test]
fn scene_tool_concurrency_parses_clamps_and_round_trips() {
    let parsed = scenes(
        r#"
            scenes {
                scene name="Council" {
                    description "council"
                    tool-concurrency 4
                }
                scene name="Zero" {
                    tool-concurrency 0
                }
            }
        "#,
    );
    let council = parsed.scene("Council").unwrap();
    assert_eq!(council.tool_concurrency, Some(4));
    let zero = parsed.scene("Zero").unwrap();
    assert_eq!(zero.tool_concurrency, Some(1), "0 clamps to sequential (1)");

    let out = config_kdl::to_kdl(&config_with_scenes(parsed.clone())).unwrap();
    assert!(out.contains("tool-concurrency 4"), "body: {out}");
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(
        parsed, reparsed.scenes,
        "the field round trips with the scene"
    );
}

#[test]
fn scene_tool_concurrency_errors() {
    for text in [
        "scenes { scene name=\"A\" { tool-concurrency \"four\" } }",
        "scenes { scene name=\"A\" { tool-concurrency 4 tool-concurrency 2 } }",
    ] {
        let err = config_kdl::from_kdl(text).unwrap_err();
        assert!(
            err.to_string().contains("tool-concurrency"),
            "{text}\n{err}"
        );
    }
}

#[test]
fn subagent_description_and_toolset_parse_and_round_trip() {
    let parsed = scenes(
        r#"
            scenes {
                scene name="Council" {
                    subagents {
                        advocate {
                            description "argue the strongest case"
                            toolset "read"
                        }
                        recorder {
                            toolset "none"
                        }
                        stenographer {
                            toolset "command"
                        }
                        editor {
                            toolset "edit"
                        }
                    }
                }
            }
        "#,
    );
    let council = parsed.scene("Council").unwrap();
    let workers = &council.subagents.workers;
    assert_eq!(
        workers.get("advocate").unwrap().toolset,
        Some(SubagentToolset::Read)
    );
    assert_eq!(
        workers.get("advocate").unwrap().description.as_deref(),
        Some("argue the strongest case")
    );
    assert_eq!(
        workers.get("recorder").unwrap().toolset,
        Some(SubagentToolset::None)
    );
    assert_eq!(
        workers.get("stenographer").unwrap().toolset,
        Some(SubagentToolset::Command)
    );
    assert_eq!(
        workers.get("editor").unwrap().toolset,
        Some(SubagentToolset::Edit)
    );

    let out = config_kdl::to_kdl(&config_with_scenes(parsed.clone())).unwrap();
    assert!(out.contains("toolset read"), "body: {out}");
    assert!(out.contains("\"argue the strongest case\""), "\n{out}");
    let reparsed = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(parsed, reparsed.scenes);
}

#[test]
fn subagent_toolset_errors() {
    let err = config_kdl::from_kdl(
        "scenes { scene name=\"A\" { subagents { helper { toolset \"write\" } } } }",
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("must be `none`, `read`, `command`, or `edit`"),
        "{err}"
    );
}

#[test]
fn scenes_parse_errors() {
    let cases: &[(&str, &str)] = &[
        ("scenes {\n    scene { }\n}", "requires a `name`"),
        ("scenes { scene name=\"\" }", "must name a scene"),
        ("scenes { default \"\" }", "must name a scene"),
        (
            "scenes {\n    scene name=\"A\" { description \"x\" }\n    scene name=\"A\"\n}",
            "duplicate",
        ),
        ("scenes { bogus }", "unknown node"),
        ("scenes { scene name=\"A\" { bogus } }", "unknown node"),
        (
            "scenes {\n    scene name=\"A\" {\n        tools {\n            enable-all\n            ask-all\n        }\n    }\n}",
            "duplicate",
        ),
        (
            "scenes { scene name=\"A\" { tools { tool \"x\" { } } } }",
            "requires `disabled` or `ask`",
        ),
        (
            "scenes { scene name=\"A\" { tools { tool \"x\" { disabled \"yes\" } } } }",
            "must be a boolean",
        ),
        (
            "scenes {\n    scene name=\"A\" {\n        tools {\n            tool \"x\" { disabled #true }\n            tool \"x\" { ask #true }\n        }\n    }\n}",
            "duplicate",
        ),
        (
            "scenes { scene name=\"A\" { tools { tool 42 { disabled } } } }",
            "tool name",
        ),
        (
            "scenes { scene name=\"A\" { tools { tool { disabled } } } }",
            "at least one tool name",
        ),
        (
            "scenes {\n    scene name=\"A\" {\n        tools {\n            enable-all { disabled }\n        }\n    }\n}",
            "takes no children",
        ),
        (
            "scenes { scene name=\"A\" { system-prompts { prelude \"  \" } } }",
            "must not be empty",
        ),
        (
            "scenes {\n    scene name=\"A\" {\n        subagents {\n            editor\n            editor\n        }\n    }\n}",
            "duplicate",
        ),
        (
            "scenes { scene name=\"A\" { subagents { editor { bogus } } } }",
            "unknown node",
        ),
        (
            "scenes { scene name=\"A\" { subagents { editor name=\"x\" } } }",
            "takes no arguments",
        ),
        (
            "scenes { scene name=\"A\" { system-prompts { bogus \"x\" } } }",
            "unknown node",
        ),
        (
            "scenes { scene name=\"A\" { before-each { turn \"x\" } } }",
            "unknown node",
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
fn scenes_chain_merges_fieldwise() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(
        &global,
        r#"
            scenes {
                scene name="Plan" {
                    description "global plan"
                    system-prompts { prelude "global prelude" }
                }
                scene name="Only-Global"
            }
        "#,
    )
    .unwrap();
    std::fs::write(
        &top,
        r#"
            scenes {
                default "Plan"
                scene name="Plan" {
                    tools { disable-all }
                }
            }
        "#,
    )
    .unwrap();

    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    assert_eq!(config.scenes.default.as_deref(), Some("Plan"));
    assert!(config.scenes.scenes.contains_key("Only-Global"));
    let plan = config.scenes.scene("Plan").unwrap();
    assert_eq!(plan.description.as_deref(), Some("global plan"));
    assert_eq!(
        plan.system_prompts.prelude.as_deref(),
        Some("global prelude")
    );
    assert_eq!(plan.tools.verb, Some(SceneToolVerb::DisableAll));
}

#[test]
fn scene_dir_loads_sorted_kdl_files_only() {
    let dir = tempfile::tempdir().unwrap();
    let scene_dir = dir.path().join(SCENE_DIR_NAME);
    std::fs::create_dir_all(&scene_dir).unwrap();
    std::fs::write(
        scene_dir.join("10-build.kdl"),
        r#"
            scenes {
                scene name="Build" { description "from drop-in" }
            }
            ignored { whatever #true }
        "#,
    )
    .unwrap();
    std::fs::write(
        scene_dir.join("20-plan.kdl"),
        r#"
            scenes {
                scene name="Plan" { description "from drop-in" }
            }
        "#,
    )
    .unwrap();
    std::fs::write(scene_dir.join("30-notes.txt"), "not kdl").unwrap();
    std::fs::create_dir_all(scene_dir.join("40-subdir.kdl")).unwrap();

    let scenes = Config::load_scene_dir(&scene_dir).scenes;
    assert_eq!(scenes.scenes.len(), 2);
    assert_eq!(
        scenes.scene("Plan").unwrap().description.as_deref(),
        Some("from drop-in")
    );
    assert_eq!(
        scenes.scene("Build").unwrap().description.as_deref(),
        Some("from drop-in")
    );

    assert_eq!(
        Config::load_scene_dir(&dir.path().join("missing")),
        SceneSet::default()
    );
}

#[test]
fn scene_dir_parse_error_warns_and_skips() {
    let dir = tempfile::tempdir().unwrap();
    let scene_dir = dir.path().join(SCENE_DIR_NAME);
    std::fs::create_dir_all(&scene_dir).unwrap();
    std::fs::write(
        scene_dir.join("10-plan.kdl"),
        r#"scenes { scene name="Plan" { tools { disable-all } } }"#,
    )
    .unwrap();
    std::fs::write(
        scene_dir.join("20-typo.kdl"),
        r#"scenes { scene name="Typo" { tools { disabled-all } } }"#,
    )
    .unwrap();

    let set = Config::load_scene_dir(&scene_dir);
    assert!(set.scenes.scene("Plan").is_some(), "valid drop-ins load");
    assert!(set.scenes.scene("Typo").is_none(), "broken file skipped");
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("scene.d/20-typo.kdl"));
    assert!(set.warnings[0].contains("(file skipped)"));
}

#[test]
fn dropin_warnings_survive_the_level_merge() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global");
    let dropins = dir.path().join("dropins");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&dropins).unwrap();
    std::fs::write(
        dropins.join("10-bad.kdl"),
        r#"scenes { scene name="Bad" { tools { disabled-all } } }"#,
    )
    .unwrap();

    let set = scene_set_from_levels(None, Vec::new(), &global, &[dropins]);
    assert!(
        set.warnings.iter().any(|warning| {
            warning.contains("scene.d/10-bad.kdl") && warning.contains("(file skipped)")
        }),
        "warnings: {:?}",
        set.warnings
    );
}

#[test]
fn scene_dir_duplicates_conflict_and_load_neither() {
    let dir = tempfile::tempdir().unwrap();
    let scene_dir = dir.path().join(SCENE_DIR_NAME);
    std::fs::create_dir_all(&scene_dir).unwrap();
    std::fs::write(
        scene_dir.join("10-plan.kdl"),
        r#"scenes { scene name="Plan" { description "one" } }"#,
    )
    .unwrap();
    std::fs::write(
        scene_dir.join("20-plan.kdl"),
        r#"scenes { scene name="Plan" { tools { ask-all } }
 scene name="Keep" }"#,
    )
    .unwrap();
    std::fs::write(
        scene_dir.join("30-blocks.kdl"),
        r#"scenes { scene name="Plan" { description "block" } }"#,
    )
    .unwrap();

    let set = Config::load_scene_dir(&scene_dir);
    assert!(set.scenes.scene("Plan").is_none(), "neither copy loads");
    assert!(set.scenes.scene("Keep").is_some(), "unaffected scenes load");
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("`Plan`"));
    assert!(set.warnings[0].contains("scene.d/10-plan.kdl"));
    assert!(set.warnings[0].contains("scene.d/20-plan.kdl"));
    assert!(set.warnings[0].contains("scene.d/30-blocks.kdl"));
}

#[test]
fn scene_levels_local_overrides_global_fieldwise() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(global.join("a.kdl"), "scenes {\n    scene name=\"B\"\n}").unwrap();
    std::fs::write(
        workspace.join("z.kdl"),
        r#"scenes { scene name="A" { system-prompts { prelude "local" } } }"#,
    )
    .unwrap();
    let global_layer = SceneSource {
        label: "config.kdl".to_string(),
        scenes: scenes(
            "scenes {\n    scene name=\"A\" {\n        description \"global\"\n        tools { ask-all }\n    }\n}",
        ),
        local: false,
    };

    let set = scene_set_from_levels(Some(global_layer), Vec::new(), &global, &[workspace]);
    let a = set.scenes.scene("A").unwrap();
    assert_eq!(a.description.as_deref(), Some("global"), "global field");
    assert_eq!(
        a.system_prompts.prelude.as_deref(),
        Some("local"),
        "the local field wins"
    );
    assert_eq!(
        a.tools.verb,
        Some(SceneToolVerb::AskAll),
        "a global-only field falls through"
    );
    assert!(set.scenes.scene("B").is_some(), "global drop-in scene");
    assert!(set.warnings.is_empty(), "cross-level names do not conflict");
}

#[test]
fn same_level_duplicates_conflict_and_load_neither() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(
            global.join("plan.kdl"),
            "scenes {\n    scene name=\"Plan\" { system-prompts { prelude \"g\" } }\n    scene name=\"Only-Global\"\n}",
        )
        .unwrap();
    let global_layer = SceneSource {
        label: "config.kdl".to_string(),
        scenes: scenes(r#"scenes { scene name="Plan" { tools { ask-all } } }"#),
        local: false,
    };

    let set = scene_set_from_levels(Some(global_layer), Vec::new(), &global, &[]);
    assert!(
        set.scenes.scene("Plan").is_none(),
        "neither global copy loads"
    );
    assert!(set.scenes.scene("Only-Global").is_some());
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("global config"));
    assert!(set.warnings[0].contains("config.kdl"));
    assert!(set.warnings[0].contains("scene.d/plan.kdl"));
}

#[test]
fn a_local_scene_survives_a_global_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(
        global.join("plan.kdl"),
        r#"scenes { scene name="Plan" { description "g1" } }"#,
    )
    .unwrap();
    let global_layer = SceneSource {
        label: "config.kdl".to_string(),
        scenes: scenes(r#"scenes { scene name="Plan" { description "g2" } }"#),
        local: false,
    };
    let local = SceneSource {
        label: "shuvarie.kdl".to_string(),
        scenes: scenes(r#"scenes { scene name="Plan" { system-prompts { prelude "local" } } }"#),
        local: true,
    };

    let set = scene_set_from_levels(Some(global_layer), vec![local], &global, &[]);
    let plan = set.scenes.scene("Plan").unwrap();
    assert_eq!(
        plan.description.as_deref(),
        None,
        "the conflicted global copies contribute nothing"
    );
    assert_eq!(plan.system_prompts.prelude.as_deref(), Some("local"));
    assert_eq!(set.warnings.len(), 1);
}

#[test]
fn local_config_layers_conflict_within_the_local_level() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global");
    std::fs::create_dir_all(&global).unwrap();
    let top = SceneSource {
        label: "shuvarie.kdl".to_string(),
        scenes: scenes(r#"scenes { scene name="Plan" { description "a" } }"#),
        local: true,
    };
    let nested = SceneSource {
        label: ".shuvarie/config.kdl".to_string(),
        scenes: scenes(
            "scenes {\n    scene name=\"Plan\" { description \"b\" }\n    scene name=\"Keep\"\n}",
        ),
        local: true,
    };
    let global_layer = SceneSource {
        label: "config.kdl".to_string(),
        scenes: ScenesConfig::default(),
        local: false,
    };

    let set = scene_set_from_levels(Some(global_layer), vec![top, nested], &global, &[]);
    assert!(set.scenes.scene("Plan").is_none());
    assert!(set.scenes.scene("Keep").is_some());
    assert!(
        set.warnings[0].contains("local config"),
        "{:#?}",
        set.warnings
    );
    assert!(set.warnings[0].contains("shuvarie.kdl"));
    assert!(set.warnings[0].contains(".shuvarie/config.kdl"));
}

#[test]
fn level_default_takes_the_highest_priority_source() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("a.kdl"), r#"scenes { default "Dropin" }"#).unwrap();
    let global_layer = SceneSource {
        label: "config.kdl".to_string(),
        scenes: scenes(r#"scenes { default "Global" }"#),
        local: false,
    };
    let local_layer = SceneSource {
        label: "shuvarie.kdl".to_string(),
        scenes: scenes(r#"scenes { default "Local" }"#),
        local: true,
    };

    let set = scene_set_from_levels(Some(global_layer), vec![local_layer], &global, &[workspace]);
    assert_eq!(
        set.scenes.default.as_deref(),
        Some("Local"),
        "config layers over drop-ins within the level, local over global"
    );
}

#[test]
fn explicit_config_records_a_single_scene_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("my.kdl");
    std::fs::write(&path, r#"scenes { scene name="A" { description "x" } }"#).unwrap();

    let config = Config::load_explicit(&path).unwrap();
    assert_eq!(config.scene_sources.len(), 1);
    assert_eq!(config.scene_sources[0].label, "my.kdl");
    assert!(config.scene_sources[0].scenes.scene("A").is_some());
}

/// An end-to-end startup against an isolated global config dir: a
/// workspace config layer plus a workspace scene.d drop-in must land in
/// the local level when `configs` is granted, and the global config's
/// scene must not shadow the local one.
#[test]
fn local_scenes_load_end_to_end_when_configs_are_granted() {
    let _lock = global_dir_lock();
    let global_home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    // SAFETY: serialized behind `global_dir_lock`.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", global_home.path()) };
    let cfg_dir = global_home.path().join(CONFIG_DIR_NAME);
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.kdl"),
        "scenes { scene name=\"Plan\" { description \"global\" } }",
    )
    .unwrap();
    let ws_dir = workspace.path().join(WORKSPACE_DIR_NAME);
    std::fs::create_dir_all(ws_dir.join("scene.d")).unwrap();
    std::fs::write(
        ws_dir.join("config.kdl"),
        "scenes { scene name=\"Plan\" { description \"local\" } }",
    )
    .unwrap();
    std::fs::write(
        ws_dir.join("scene.d").join("draft.kdl"),
        "scenes { scene name=\"Draft\" { description \"drop-in\" } }",
    )
    .unwrap();

    let grants = crate::trusts::TrustGrants::from_categories([
        crate::trusts::Category::Configs,
        crate::trusts::Category::Contexts,
    ]);
    let config = Config::load_trusted(workspace.path(), &grants).unwrap();
    let set = Config::load_scenes(&config, workspace.path(), &grants, None).unwrap();
    // SAFETY: restoring the test process env.
    unsafe { std::env::remove_var("XDG_CONFIG_HOME") };

    let plan = set.scenes.scene("Plan").unwrap();
    assert_eq!(plan.description.as_deref(), Some("local"), "local wins");
    assert_eq!(
        set.scenes.scene("Draft").unwrap().description.as_deref(),
        Some("drop-in")
    );
    assert!(set.warnings.is_empty());
}

/// Without the global config file the local layers must still form the
/// local level: two workspace files defining the same scene name are a
/// same-level conflict, not a cross-level override.
/// A workspace-root `./scene.d` loads as a local source too — the same
/// level as the nested `<WORKSPACE_DIR_NAME>/scene.d`, so a scene name
/// defined in both is a same-level conflict and neither copy loads.
#[test]
fn root_scene_dir_loads_as_a_local_source() {
    let _lock = global_dir_lock();
    let global_home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let ws_dir = workspace.path().join(WORKSPACE_DIR_NAME);
    std::fs::create_dir_all(ws_dir.join("scene.d")).unwrap();
    std::fs::create_dir_all(workspace.path().join("scene.d")).unwrap();
    std::fs::write(
            workspace.path().join("scene.d").join("root.kdl"),
            "scenes {\n    scene name=\"Plan\" { description \"root\" }\n    scene name=\"Only-Root\"\n}",
        )
        .unwrap();
    std::fs::write(
            ws_dir.join("scene.d").join("nested.kdl"),
            "scenes {\n    scene name=\"Plan\" { description \"nested\" }\n    scene name=\"Only-Nested\"\n}",
        )
        .unwrap();

    let grants = crate::trusts::TrustGrants::from_categories([crate::trusts::Category::Configs]);
    // SAFETY: serialized behind `global_dir_lock`.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", global_home.path()) };
    let config = Config::load_trusted(workspace.path(), &grants).unwrap();
    let set = Config::load_scenes(&config, workspace.path(), &grants, None).unwrap();
    // SAFETY: restoring the test process env.
    unsafe { std::env::remove_var("XDG_CONFIG_HOME") };

    assert!(
        set.scenes.scene("Plan").is_none(),
        "same name across local scene.d dirs conflicts"
    );
    assert!(set.scenes.scene("Only-Root").is_some());
    assert!(set.scenes.scene("Only-Nested").is_some());
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("scene.d/root.kdl"));
    assert!(set.warnings[0].contains("scene.d/nested.kdl"));
}

#[test]
fn local_layers_conflict_even_without_a_global_config() {
    let _lock = global_dir_lock();
    let global_home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    // SAFETY: serialized behind `global_dir_lock`.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", global_home.path()) };
    let ws_dir = workspace.path().join(WORKSPACE_DIR_NAME);
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(
        workspace.path().join(LOCAL_CONFIG_FILE_NAME),
        "scenes { scene name=\"Plan\" { description \"top\" } }",
    )
    .unwrap();
    std::fs::write(
        ws_dir.join("config.kdl"),
        "scenes { scene name=\"Plan\" { description \"nested\" } }",
    )
    .unwrap();

    let grants = crate::trusts::TrustGrants::from_categories([crate::trusts::Category::Configs]);
    let config = Config::load_trusted(workspace.path(), &grants).unwrap();
    let set = Config::load_scenes(&config, workspace.path(), &grants, None).unwrap();
    // SAFETY: restoring the test process env.
    unsafe { std::env::remove_var("XDG_CONFIG_HOME") };

    assert!(
        set.scenes.scene("Plan").is_none(),
        "same-name local layers conflict"
    );
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("local config"));
    assert!(set.warnings[0].contains(LOCAL_CONFIG_FILE_NAME));
    assert!(set.warnings[0].contains(".shuvarie-dev/config.kdl"));
}
