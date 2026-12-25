use super::*;
use crate::config_kdl;
use crate::layer::*;
use crate::paths::global_dir_lock;
use crate::*;

fn themes(text: &str) -> ThemesConfig {
    config_kdl::from_kdl(text).unwrap().themes
}

fn config_with_themes(th: ThemesConfig) -> Config {
    Config {
        themes: th,
        ..Config::default()
    }
}

fn theme_example() -> &'static str {
    r##"
            themes {
                theme name="Ayu" {
                    bg "#0b0e14"
                    surface "#151a23"
                    surface-focused "#1c2230"
                    overlay "#1f2430"
                    accent "#ffb454"
                    accent-bg "#2d3644"
                    selection "#2d4a63"
                    text "#e6e1cf"
                    text-dim "#8a919e"
                    text-muted "#5c6773"
                    prompt-bg "#1c2130"
                    running-bg "#20283a"
                    success-bg "#1c2b23"
                    warning-bg "#322b1a"
                    error-bg "#331d19"
                    diff-add-bg "#203528"
                    diff-add-emph-bg "#2c4f3a"
                    diff-del-bg "#3a2224"
                    diff-del-emph-bg "#543032"
                    success "#a6cc70"
                    warning "#e6b674"
                    error "#f07178"
                    code-keyword "#ff8f40"
                    code-string "#aad94c"
                    code-type "#59c2ff"
                    code-function "#ffb454"
                }
                theme name="One Dark" {
                    bg "#282c34"
                    accent "#98c379"
                }
            }
        "##
}

#[test]
fn themes_absent_by_default() {
    let parsed = config_kdl::from_kdl("ui { frame-rate 30 }").unwrap();
    assert_eq!(parsed.themes, ThemesConfig::default());
    assert!(parsed.themes.themes.is_empty());
    assert!(
        !config_kdl::to_kdl(&Config::default())
            .unwrap()
            .contains("themes")
    );
}

#[test]
fn themes_full_example_parses() {
    let parsed = themes(theme_example());
    assert_eq!(parsed.themes.len(), 2);

    let ayu = parsed.theme("Ayu").unwrap();
    assert_eq!(
        ayu.colors.len(),
        THEME_ROLES.len(),
        "every palette role is set",
    );
    assert_eq!(ayu.colors.get("bg"), Some(&(11, 14, 20)));
    assert_eq!(ayu.colors.get("accent"), Some(&(255, 180, 84)));
    assert_eq!(ayu.colors.get("success"), Some(&(166, 204, 112)));
    assert_eq!(ayu.colors.get("code-keyword"), Some(&(255, 143, 64)));
    assert_eq!(ayu.colors.get("code-string"), Some(&(170, 217, 76)));

    let one_dark = parsed.theme("One Dark").unwrap();
    assert_eq!(one_dark.colors.get("bg"), Some(&(40, 44, 52)));
    assert_eq!(one_dark.colors.get("accent"), Some(&(152, 195, 121)));
    assert_eq!(
        one_dark.colors.len(),
        2,
        "unset roles keep the Faerun values"
    );
}

#[test]
fn themes_round_trip() {
    let parsed = themes(theme_example());
    let out = config_kdl::to_kdl(&config_with_themes(parsed.clone())).unwrap();
    assert!(out.contains("theme name=Ayu"), "body: {out}");
    assert!(out.contains("0b0e14"), "body: {out}");
    assert_eq!(config_kdl::from_kdl(&out).unwrap().themes, parsed);
}

#[test]
fn themes_bare_theme_stays_declared() {
    let parsed = themes(r##"themes { theme name="Only" }"##);
    assert!(parsed.theme("Only").unwrap().colors.is_empty());
    let out = config_kdl::to_kdl(&config_with_themes(parsed.clone())).unwrap();
    assert!(out.contains("theme name=Only"), "body: {out}");
    assert_eq!(config_kdl::from_kdl(&out).unwrap().themes, parsed);
}

#[test]
fn ui_theme_round_trips() {
    let parsed = config_kdl::from_kdl("ui { theme \"Ayu\" }").unwrap();
    assert_eq!(parsed.ui.theme.as_deref(), Some("Ayu"));
    let out = config_kdl::to_kdl(&parsed).unwrap();
    assert!(out.contains("theme Ayu"), "body: {out}");
    assert_eq!(config_kdl::from_kdl(&out).unwrap().ui, parsed.ui);
    assert!(
        !config_kdl::to_kdl(&Config::default())
            .unwrap()
            .contains("theme")
    );
}

#[test]
fn themes_parse_errors() {
    let cases: &[(&str, &str)] = &[
        ("themes { theme { } }", "requires a `name`"),
        ("themes { theme name=\"\" }", "must name a theme"),
        (
            "themes {\n    theme name=\"A\" { bg \"#000000\" }\n    theme name=\"A\"\n}",
            "duplicate",
        ),
        ("themes { bogus }", "unknown node"),
        (
            "themes { theme name=\"A\" { bogus \"#000000\" } }",
            "unknown color",
        ),
        (
            "themes { theme name=\"A\" { accent } }",
            "requires a color value",
        ),
        (
            "themes { theme name=\"A\" { bg \"#00\" } }",
            "must be a hex color",
        ),
        (
            "themes { theme name=\"A\" { bg \"#gggggg\" } }",
            "must be a hex color",
        ),
        (
            "themes { theme name=\"A\" { bg \"#12345\" } }",
            "must be a hex color",
        ),
        (
            "themes { theme name=\"A\" { bg \"#00000000\" } }",
            "must be a hex color",
        ),
        (
            "themes { theme name=\"A\" { bg \"#00000g\" } }",
            "must be a hex color",
        ),
        (
            "themes {\n    theme name=\"A\" {\n        bg \"#000000\"\n        bg \"#111111\"\n    }\n}",
            "duplicate",
        ),
        (
            "themes { theme name=\"A\" { bg \"#000000\" { nested } } }",
            "takes no children",
        ),
        (
            "themes { theme name=\"A\" 42 }",
            "takes no positional arguments",
        ),
        (
            "themes { theme name=\"A\" wrong=\"x\" }",
            "unknown property",
        ),
        ("ui { theme \"\" }", "must name a theme"),
        ("ui { theme \"  \" }", "must name a theme"),
        ("ui { theme \"a\" \"b\" }", "takes a single argument"),
    ];
    for (text, expected) in cases {
        let error = config_kdl::from_kdl(text).unwrap_err();
        assert!(error.to_string().contains(expected), "{text}\n{error}");
    }
}

#[test]
fn themes_chain_merges_fieldwise() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.kdl");
    let top = dir.path().join("shuvarie.kdl");
    std::fs::write(
        &global,
        r##"
            themes {
                theme name="Ayu" {
                    bg "#0b0e14"
                    accent "#ffb454"
                }
                theme name="Only-Global" {
                    accent "#ff0000"
                }
            }
        "##,
    )
    .unwrap();
    std::fs::write(
        &top,
        r##"
            themes {
                theme name="Ayu" {
                    accent "#00ff00"
                }
            }
        "##,
    )
    .unwrap();

    let config = Config::load_chain(&[(top, true), (global, false)]).unwrap();
    assert!(
        config
            .themes
            .themes
            .contains_key(&("Only-Global".to_string(), None))
    );
    let ayu = config.themes.theme("Ayu").unwrap();
    assert_eq!(
        ayu.colors.get("bg"),
        Some(&(11, 14, 20)),
        "the top file only overrides its own roles"
    );
    assert_eq!(ayu.colors.get("accent"), Some(&(0, 255, 0)));
}

#[test]
fn theme_dir_loads_sorted_kdl_files_only() {
    let dir = tempfile::tempdir().unwrap();
    let themes_dir = dir.path().join(THEMES_DIR_NAME);
    std::fs::create_dir_all(&themes_dir).unwrap();
    std::fs::write(
        themes_dir.join("10-ayu.kdl"),
        r##"
            themes {
                theme name="Ayu" { accent "#ffb454" }
            }
            ignored { whatever #true }
        "##,
    )
    .unwrap();
    std::fs::write(
        themes_dir.join("20-dark.kdl"),
        r##"
            themes {
                theme name="One Dark" { accent "#98c379" }
            }
        "##,
    )
    .unwrap();
    std::fs::write(themes_dir.join("30-notes.txt"), "not kdl").unwrap();
    std::fs::create_dir_all(themes_dir.join("40-subdir.kdl")).unwrap();

    let set = Config::load_theme_dir(&themes_dir);
    assert_eq!(set.themes.themes.len(), 2);
    assert!(set.themes.theme("Ayu").is_some());
    assert!(set.themes.theme("One Dark").is_some());
    assert!(set.warnings.is_empty());

    assert_eq!(
        Config::load_theme_dir(&dir.path().join("missing")),
        ThemeSet::default()
    );
}

#[test]
fn theme_dir_parse_error_warns_and_skips() {
    let dir = tempfile::tempdir().unwrap();
    let themes_dir = dir.path().join(THEMES_DIR_NAME);
    std::fs::create_dir_all(&themes_dir).unwrap();
    std::fs::write(
        themes_dir.join("10-ayu.kdl"),
        r##"themes { theme name="Ayu" { accent "#ffb454" } }"##,
    )
    .unwrap();
    std::fs::write(
        themes_dir.join("20-bad.kdl"),
        r##"themes { theme name="Bad" { primary-color "#ff0000" } }"##,
    )
    .unwrap();

    let set = Config::load_theme_dir(&themes_dir);
    assert!(
        set.themes.theme("Ayu").is_some(),
        "the parseable file still loads"
    );
    assert!(set.themes.theme("Bad").is_none());
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("themes.d/20-bad.kdl"));
    assert!(set.warnings[0].contains("(file skipped)"));
}

#[test]
fn theme_dropin_warnings_survive_the_level_merge() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global");
    let dropins = dir.path().join("dropins");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::create_dir_all(&dropins).unwrap();
    std::fs::write(
        dropins.join("10-bad.kdl"),
        r##"themes { theme name="Bad" { accent "not-a-color" } }"##,
    )
    .unwrap();

    let set = theme_set_from_levels(None, Vec::new(), &global, &[dropins]);
    assert!(
        set.warnings.iter().any(|warning| {
            warning.contains("themes.d/10-bad.kdl") && warning.contains("(file skipped)")
        }),
        "warnings: {:?}",
        set.warnings
    );
}

#[test]
fn theme_dir_duplicates_conflict_and_load_neither() {
    let dir = tempfile::tempdir().unwrap();
    let themes_dir = dir.path().join(THEMES_DIR_NAME);
    std::fs::create_dir_all(&themes_dir).unwrap();
    std::fs::write(
        themes_dir.join("10-ayu.kdl"),
        r##"themes { theme name="Ayu" { accent "#ffb454" } }"##,
    )
    .unwrap();
    std::fs::write(
        themes_dir.join("20-ayu.kdl"),
        r##"themes { theme name="Ayu" { accent "#00ff00" } }"##,
    )
    .unwrap();

    let set = Config::load_theme_dir(&themes_dir);
    assert!(set.themes.theme("Ayu").is_none(), "neither copy loads");
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("theme dir"));
    assert!(set.warnings[0].contains("10-ayu.kdl"));
    assert!(set.warnings[0].contains("20-ayu.kdl"));
}

#[test]
fn theme_levels_local_overrides_global_fieldwise() {
    let global = ThemeSource {
        label: "config.kdl".to_string(),
        themes: themes(
            r##"
                themes {
                    theme name="Ayu" {
                        bg "#0b0e14"
                        accent "#ffb454"
                    }
                    theme name="Only-Global"
                }
            "##,
        ),
        local: false,
    };
    let local = ThemeSource {
        label: "shuvarie.kdl".to_string(),
        themes: themes(
            r##"
                themes {
                    theme name="Ayu" {
                        accent "#00ff00"
                    }
                }
            "##,
        ),
        local: true,
    };

    let set = theme_set_from_levels(
        Some(global),
        vec![local],
        std::path::Path::new("missing"),
        &[],
    );
    let ayu = set.themes.theme("Ayu").unwrap();
    assert_eq!(
        ayu.colors.get("bg"),
        Some(&(11, 14, 20)),
        "the local level only overrides its own roles"
    );
    assert_eq!(ayu.colors.get("accent"), Some(&(0, 255, 0)));
    assert!(set.themes.theme("Only-Global").is_some());
    assert!(set.warnings.is_empty());
}

#[test]
fn theme_dir_duplicates_conflict_across_sources_of_one_level() {
    let global = ThemeSource {
        label: "config.kdl".to_string(),
        themes: themes(r##"themes { theme name="Ayu" { accent "#ffb454" } }"##),
        local: false,
    };
    let first = ThemeSource {
        label: "themes.d/10-ayu.kdl".to_string(),
        themes: themes(r##"themes { theme name="Ayu" { accent "#00ff00" } }"##),
        local: true,
    };
    let second = ThemeSource {
        label: "themes.d/20-ayu.kdl".to_string(),
        themes: themes(r##"themes { theme name="Ayu" { accent "#0000ff" } }"##),
        local: true,
    };

    let set = theme_set_from_levels(
        Some(global),
        vec![first, second],
        std::path::Path::new("missing"),
        &[],
    );
    assert_eq!(
        set.themes.theme("Ayu").unwrap().colors.get("accent"),
        Some(&(255, 180, 84)),
        "the local copies conflict, the global one survives"
    );
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("local config"));
    assert!(set.warnings[0].contains("themes.d/10-ayu.kdl"));
    assert!(set.warnings[0].contains("themes.d/20-ayu.kdl"));
}

#[test]
fn explicit_config_records_a_single_theme_source() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("custom.kdl");
    std::fs::write(
        &file,
        "themes { theme name=\"Ayu\" { accent \"#ffb454\" } }",
    )
    .unwrap();

    let config = Config::load_explicit(&file).unwrap();
    assert_eq!(config.theme_sources.len(), 1);
    assert!(config.theme_sources[0].local);
    assert_eq!(config.theme_sources[0].label, "custom.kdl");
}

/// An end-to-end startup against an isolated global config dir: a
/// workspace theme layer plus a workspace themes.d drop-in must land in
/// the local level when `configs` is granted, and the global config's
/// theme must not shadow the local one.
#[test]
fn local_themes_load_end_to_end_when_configs_are_granted() {
    let _lock = global_dir_lock();
    let global_home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    // SAFETY: serialized behind `global_dir_lock`.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", global_home.path()) };
    let cfg_dir = global_home.path().join(CONFIG_DIR_NAME);
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.kdl"),
        "themes { theme name=\"Ayu\" { accent \"#111111\" } }",
    )
    .unwrap();
    let ws_dir = workspace.path().join(WORKSPACE_DIR_NAME);
    std::fs::create_dir_all(ws_dir.join("themes.d")).unwrap();
    std::fs::write(
        ws_dir.join("config.kdl"),
        "themes { theme name=\"Ayu\" { accent \"#222222\" } }",
    )
    .unwrap();
    std::fs::write(
        ws_dir.join("themes.d").join("draft.kdl"),
        "themes { theme name=\"Draft\" { accent \"#333333\" } }",
    )
    .unwrap();

    let grants = crate::trusts::TrustGrants::from_categories([
        crate::trusts::Category::Configs,
        crate::trusts::Category::Contexts,
    ]);
    let config = Config::load_trusted(workspace.path(), &grants).unwrap();
    let set = Config::load_themes(&config, workspace.path(), &grants, None).unwrap();
    // SAFETY: restoring the test process env.
    unsafe { std::env::remove_var("XDG_CONFIG_HOME") };

    let resolved = set.resolve(Some("Ayu"), ThemeVariant::Dark);
    assert_eq!(
        resolved.colors.accent,
        (34, 34, 34),
        "the local layer's accent wins"
    );
    assert_eq!(
        resolved.colors.bg,
        ThemeColors::faerun().bg,
        "unset roles keep the built-in values"
    );
    assert!(set.themes.theme("Draft").is_some(), "drop-ins load too");
    assert!(set.warnings.is_empty());
}

#[test]
fn resolve_falls_back_to_faerun_and_warns_on_unknown_names() {
    let set = ThemeSet::default();
    assert_eq!(
        set.resolve(None, ThemeVariant::Dark).colors,
        ThemeColors::faerun()
    );
    assert_eq!(
        set.resolve(None, ThemeVariant::Light).colors,
        ThemeColors::faerun_light()
    );
    assert_eq!(
        set.resolve(Some("Faerun"), ThemeVariant::Light).colors,
        ThemeColors::faerun_light()
    );
    assert!(
        set.resolve(Some("Faerun"), ThemeVariant::Dark)
            .warnings
            .is_empty()
    );
    assert_eq!(
        set.resolve(Some("Nord"), ThemeVariant::Dark).colors,
        ThemeColors::faerun()
    );
    let warnings = set.resolve(Some("Nord"), ThemeVariant::Light).warnings;
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("Nord"));
}

#[test]
fn builtins_resolve_by_name_and_variant() {
    let set = ThemeSet::default();
    // The unset default stays Faerun by mode.
    assert_eq!(
        set.resolve(None, ThemeVariant::Dark).colors,
        ThemeColors::faerun()
    );
    // Plain names pick the family's definition for the detected mode.
    assert_eq!(
        set.resolve(Some("Tokyo Night"), ThemeVariant::Dark).colors,
        ThemeColors::tokyo_night_night()
    );
    assert_eq!(
        set.resolve(Some("Tokyo Night"), ThemeVariant::Light).colors,
        ThemeColors::tokyo_night_day()
    );
    assert_eq!(
        set.resolve(Some("Kanagawa"), ThemeVariant::Dark).colors,
        ThemeColors::kanagawa_wave()
    );
    assert_eq!(
        set.resolve(Some("Kanagawa"), ThemeVariant::Light).colors,
        ThemeColors::kanagawa_lotus()
    );
    assert_eq!(
        set.resolve(Some("Ayu"), ThemeVariant::Light).colors,
        ThemeColors::ayu_light()
    );
    assert_eq!(
        set.resolve(Some("One"), ThemeVariant::Dark).colors,
        ThemeColors::one_dark()
    );
    assert_eq!(
        set.resolve(Some("Sha-Chi"), ThemeVariant::Dark).colors,
        ThemeColors::sha_chi_dark()
    );
    assert_eq!(
        set.resolve(Some("Sha-Chi"), ThemeVariant::Light).colors,
        ThemeColors::sha_chi_light()
    );
    // Explicit variants ignore the detected mode.
    assert_eq!(
        set.resolve(Some("Tokyo Night:storm"), ThemeVariant::Light)
            .colors,
        ThemeColors::tokyo_night_storm()
    );
    assert_eq!(
        set.resolve(Some("Kanagawa:dragon"), ThemeVariant::Light)
            .colors,
        ThemeColors::kanagawa_dragon()
    );
    assert_eq!(
        set.resolve(Some("Ayu:light"), ThemeVariant::Dark).colors,
        ThemeColors::ayu_light()
    );
    assert_eq!(
        set.resolve(Some("One:light"), ThemeVariant::Dark).colors,
        ThemeColors::one_light()
    );
    assert_eq!(
        set.resolve(Some("Sha-Chi:dark"), ThemeVariant::Light)
            .colors,
        ThemeColors::sha_chi_dark()
    );
    assert_eq!(
        set.resolve(Some("Sha-Chi:light"), ThemeVariant::Dark)
            .colors,
        ThemeColors::sha_chi_light()
    );
    assert_eq!(
        set.resolve(Some("Faerun:dark"), ThemeVariant::Light).colors,
        ThemeColors::faerun()
    );
    assert_eq!(
        set.resolve(Some("Faerun:light"), ThemeVariant::Dark).colors,
        ThemeColors::faerun_light()
    );
    assert!(
        set.resolve(Some("Kanagawa:wave"), ThemeVariant::Dark)
            .warnings
            .is_empty()
    );
    // An unknown theme still warns and falls back to Faerun.
    assert!(
        !set.resolve(Some("Tokyp"), ThemeVariant::Dark)
            .warnings
            .is_empty()
    );
}

#[test]
fn choices_list_every_palette_in_picker_order() {
    let set = ThemeSet::default();
    let choices = set.choices(ThemeVariant::Dark);
    let prefs: Vec<Option<&str>> = choices.iter().map(|c| c.pref.as_deref()).collect();
    assert_eq!(
        prefs,
        vec![
            None,
            Some("Faerun:dark"),
            Some("Faerun:light"),
            Some("Tokyo Night"),
            Some("Tokyo Night:night"),
            Some("Tokyo Night:storm"),
            Some("Tokyo Night:day"),
            Some("Kanagawa"),
            Some("Kanagawa:wave"),
            Some("Kanagawa:dragon"),
            Some("Kanagawa:lotus"),
            Some("Ayu"),
            Some("Ayu:dark"),
            Some("Ayu:light"),
            Some("One"),
            Some("One:dark"),
            Some("One:light"),
            Some("Sha-Chi"),
            Some("Sha-Chi:dark"),
            Some("Sha-Chi:light"),
        ]
    );
    assert_eq!(choices[0].colors, ThemeColors::faerun());
    assert_eq!(choices[0].label, "Faerun");
    assert_eq!(
        choices[1].label, "Faerun",
        "Faerun dark is Faerun's own row"
    );
    assert_eq!(choices[1].variant.as_deref(), Some("dark"));
    assert_eq!(choices[1].colors, ThemeColors::faerun());
    assert_eq!(choices[2].colors, ThemeColors::faerun_light());
    assert_eq!(choices[4].colors, ThemeColors::tokyo_night_night());
    assert_eq!(choices[10].colors, ThemeColors::kanagawa_lotus());
    assert_eq!(choices[19].colors, ThemeColors::sha_chi_light());
}

#[test]
fn choices_include_user_themes_and_shadow_builtins() {
    let set = theme_set(
        r##"
            themes {
                theme name="Nord" { accent "#111111" }
                theme name="Ayu" variant="light" mode="light" { accent "#222222" }
                theme name="Faerun" variant="light" mode="light" { accent "#333333" }
            }
        "##,
    );
    let choices = set.choices(ThemeVariant::Dark);
    let find = |pref: &str| {
        choices
            .iter()
            .find(|c| c.pref.as_deref() == Some(pref))
            .expect("choice")
    };
    // The user base theme is listed after the built-ins…
    assert_eq!(find("Nord").label, "Nord");
    assert_eq!(find("Nord").colors.accent, (17, 17, 17));
    // …a user variant shadows the built-in variant row (not duplicated)…
    assert!(find("Ayu:light").colors.accent == (34, 34, 34));
    // …and a shadowed built-in definition resolves to the user colors.
    assert_eq!(find("Faerun:light").colors.accent, (51, 51, 51));
}

#[test]
fn ui_theme_builtin_values_round_trip() {
    let text = "ui { theme \"Kanagawa:wave\" }";
    let config = config_kdl::from_kdl(text).unwrap();
    assert_eq!(config.ui.theme.as_deref(), Some("Kanagawa:wave"));
    let out = config_kdl::to_kdl(&config).unwrap();
    assert!(out.contains("theme Kanagawa:wave"), "body: {out}");
    let config = config_kdl::from_kdl(&out).unwrap();
    assert_eq!(config.ui.theme.as_deref(), Some("Kanagawa:wave"));

    let text = "ui { theme \"Tokyo Night:night\" }";
    let config = config_kdl::from_kdl(text).unwrap();
    assert_eq!(config.ui.theme.as_deref(), Some("Tokyo Night:night"));
    let out = config_kdl::to_kdl(&config).unwrap();
    assert!(out.contains("\"Tokyo Night:night\""), "body: {out}");
    assert_eq!(config_kdl::from_kdl(&out).unwrap(), config);
}

#[test]
fn resolve_applies_overrides_fieldwise_over_faerun() {
    let set = ThemeSet {
        themes: themes(
            r##"
                themes {
                    theme name="Ayu" {
                        accent "#ffb454"
                        text-dim "#8a919e"
                    }
                }
            "##,
        ),
        warnings: Vec::new(),
    };
    let resolved = set.resolve(Some("Ayu"), ThemeVariant::Dark);
    assert_eq!(resolved.colors.accent, (255, 180, 84));
    assert_eq!(resolved.colors.text_dim, (138, 145, 158));
    assert_eq!(
        resolved.colors.text,
        ThemeColors::faerun().text,
        "unset roles keep the built-in values"
    );
    assert!(resolved.warnings.is_empty());
}

#[test]
fn a_user_defined_faerun_shadows_the_builtin() {
    let set = ThemeSet {
        themes: themes(
            r##"
                themes {
                    theme name="Faerun" {
                        accent "#ff0000"
                    }
                }
            "##,
        ),
        warnings: Vec::new(),
    };
    let resolved = set.resolve(Some("Faerun"), ThemeVariant::Dark);
    assert_eq!(resolved.colors.accent, (255, 0, 0));
    assert_eq!(
        resolved.colors.bg,
        ThemeColors::faerun().bg,
        "the built-in palette still fills the unset roles"
    );
    assert!(resolved.warnings.is_empty());
}

fn theme_set(text: &str) -> ThemeSet {
    ThemeSet {
        themes: themes(text),
        warnings: Vec::new(),
    }
}

#[test]
fn theme_variant_and_mode_round_trip() {
    let parsed = themes(
        r##"
            themes {
                theme name="Ayu" variant="light" mode="light" {
                    accent "#ffb454"
                }
                theme name="Ayu" {
                    accent "#ff8800"
                }
            }
        "##,
    );
    assert_eq!(parsed.themes.len(), 2, "base and variant coexist");
    assert!(
        parsed.theme("Ayu").is_some(),
        "the base definition is keyed"
    );
    assert!(parsed.theme("Ayu").unwrap().mode == ThemeVariant::Dark);

    let defs = parsed.defs("Ayu");
    assert_eq!(defs.len(), 2);
    assert!(defs[0].variant.is_none(), "base first");
    assert_eq!(defs[1].variant.as_deref(), Some("light"));
    assert_eq!(defs[1].mode, ThemeVariant::Light);

    let out = config_kdl::to_kdl(&config_with_themes(parsed.clone())).unwrap();
    assert!(out.contains("variant=light"), "body: {out}");
    assert!(out.contains("mode=light"), "body: {out}");
    assert_eq!(config_kdl::from_kdl(&out).unwrap().themes, parsed);
}

#[test]
fn theme_mode_defaults_to_dark_and_is_omitted_from_saves() {
    let parsed = themes(r##"themes { theme name="A" { accent "#000000" } }"##);
    assert_eq!(parsed.defs("A")[0].mode, ThemeVariant::Dark);
    let out = config_kdl::to_kdl(&config_with_themes(parsed.clone())).unwrap();
    assert!(!out.contains("mode"), "body: {out}");
    assert_eq!(config_kdl::from_kdl(&out).unwrap().themes, parsed);
}

#[test]
fn theme_variant_and_mode_parse_errors() {
    let cases: &[(&str, &str)] = &[
        (
            "themes { theme name=\"A\" variant=\"\" { accent \"#000000\" } }",
            "must name a variant",
        ),
        (
            "themes { theme name=\"A\" mode=\"blue\" { accent \"#000000\" } }",
            "must be `dark` or `light`",
        ),
        (
            "themes {\n    theme name=\"A\" variant=\"light\" { accent \"#000000\" }\n    theme name=\"A\" variant=\"light\"\n}",
            "duplicate",
        ),
        (
            "themes { theme name=\"A\" mode=\"dark\" mode=\"light\" { accent \"#000000\" } }",
            "duplicate",
        ),
        (
            "themes { theme name=\"A\" wrong=\"x\" { accent \"#000000\" } }",
            "unknown property",
        ),
    ];
    for (text, expected) in cases {
        let error = config_kdl::from_kdl(text).unwrap_err();
        assert!(error.to_string().contains(expected), "{text}\n{error}");
    }
}

#[test]
fn theme_variant_conflicts_within_a_level_drop_the_variant_only() {
    let global = ThemeSource {
        label: "config.kdl".to_string(),
        themes: themes(r##"themes { theme name="Ayu" { accent "#ffb454" } }"##),
        local: false,
    };
    let first = ThemeSource {
        label: "themes.d/10-ayu.kdl".to_string(),
        themes: themes(r##"themes { theme name="Ayu" variant="light" { accent "#00ff00" } }"##),
        local: true,
    };
    let second = ThemeSource {
        label: "themes.d/20-ayu.kdl".to_string(),
        themes: themes(r##"themes { theme name="Ayu" variant="light" { accent "#0000ff" } }"##),
        local: true,
    };

    let set = theme_set_from_levels(
        Some(global),
        vec![first, second],
        std::path::Path::new("missing"),
        &[],
    );
    assert_eq!(set.themes.defs("Ayu").len(), 1, "the base def survives");
    assert!(set.themes.theme("Ayu").is_some());
    assert_eq!(set.warnings.len(), 1, "warnings: {:?}", set.warnings);
    assert!(set.warnings[0].contains("theme `Ayu:light`"));
    assert!(set.warnings[0].contains("themes.d/10-ayu.kdl"));
    assert!(set.warnings[0].contains("themes.d/20-ayu.kdl"));
}

#[test]
fn theme_variants_merge_across_levels() {
    let global = ThemeSource {
        label: "config.kdl".to_string(),
        themes: themes(r##"themes { theme name="Ayu" { accent "#ffb454" } }"##),
        local: false,
    };
    let local = ThemeSource {
        label: "shuvarie.kdl".to_string(),
        themes: themes(r##"themes { theme name="Ayu" variant="light" { accent "#00ff00" } }"##),
        local: true,
    };

    let set = theme_set_from_levels(
        Some(global),
        vec![local],
        std::path::Path::new("missing"),
        &[],
    );
    assert_eq!(set.themes.defs("Ayu").len(), 2);
    assert!(set.warnings.is_empty());
}

#[test]
fn resolve_picks_by_mode_with_a_base_definition() {
    let set = theme_set(
        r##"
            themes {
                theme name="Ayu" { accent "#111111" }
                theme name="Ayu" variant="light" mode="light" { accent "#222222" }
            }
        "##,
    );
    assert_eq!(
        set.resolve(Some("Ayu"), ThemeVariant::Dark).colors.accent,
        (17, 17, 17)
    );
    assert_eq!(
        set.resolve(Some("Ayu"), ThemeVariant::Light).colors.accent,
        (34, 34, 34)
    );
    assert_eq!(
        set.resolve(Some("Ayu:light"), ThemeVariant::Dark)
            .colors
            .accent,
        (34, 34, 34),
        "an explicit variant ignores the detected mode"
    );
}

#[test]
fn resolve_no_base_theme_picks_by_mode() {
    let set = theme_set(
        r##"
            themes {
                theme name="Solarized" variant="solarized-light" mode="light" { accent "#111111" }
                theme name="Solarized" variant="solarized-dark" mode="dark" { accent "#222222" }
            }
        "##,
    );
    assert_eq!(
        set.resolve(Some("Solarized"), ThemeVariant::Dark)
            .colors
            .accent,
        (34, 34, 34)
    );
    assert_eq!(
        set.resolve(Some("Solarized"), ThemeVariant::Light)
            .colors
            .accent,
        (17, 17, 17)
    );
}

#[test]
fn resolve_light_base_wins_on_light_terminals() {
    let set = theme_set(
        r##"
            themes {
                theme name="Paper" mode="light" { accent "#111111" }
                theme name="Paper" variant="midnight" mode="dark" { accent "#222222" }
            }
        "##,
    );
    assert_eq!(
        set.resolve(Some("Paper"), ThemeVariant::Dark).colors.accent,
        (34, 34, 34)
    );
    assert_eq!(
        set.resolve(Some("Paper"), ThemeVariant::Light)
            .colors
            .accent,
        (17, 17, 17),
        "the base definition matches the mode"
    );
}

#[test]
fn resolve_falls_back_to_base_then_first_remaining() {
    let set = theme_set(
        r##"
            themes {
                theme name="A" { accent "#111111" }
                theme name="A" variant="bright" mode="light" { accent "#222222" }
                theme name="B" variant="solar" mode="light" { accent "#333333" }
            }
        "##,
    );
    assert_eq!(
        set.resolve(Some("A"), ThemeVariant::Dark).colors.accent,
        (17, 17, 17),
        "no mode matches: the base definition keeps the theme alive"
    );
    assert_eq!(
        set.resolve(Some("B"), ThemeVariant::Dark).colors.accent,
        (51, 51, 51),
        "no base: the first remaining definition wins over Faerun"
    );
}

#[test]
fn resolve_unknown_explicit_variant_warns_and_falls_back() {
    let set = theme_set(r##"themes { theme name="Ayu" { accent "#111111" } }"##);
    let resolved = set.resolve(Some("Ayu:midnight"), ThemeVariant::Dark);
    assert_eq!(resolved.colors, ThemeColors::faerun());
    assert_eq!(resolved.warnings.len(), 1);
    assert!(resolved.warnings[0].contains("Ayu:midnight"));
    assert!(resolved.warnings[0].contains("midnight"));
}

#[test]
fn resolve_exact_name_wins_over_variant_split() {
    let set = theme_set(
        r##"
            themes {
                theme name="One:Dark" { accent "#111111" }
                theme name="One" { accent "#222222" }
            }
        "##,
    );
    assert_eq!(
        set.resolve(Some("One:Dark"), ThemeVariant::Dark)
            .colors
            .accent,
        (17, 17, 17),
        "the whole string names a theme"
    );
}

#[test]
fn resolve_user_defs_shadow_builtins_per_variant() {
    let set = theme_set(
        r##"
            themes {
                theme name="Faerun" variant="light" mode="light" { accent "#111111" }
            }
        "##,
    );
    assert_eq!(
        set.resolve(Some("Faerun"), ThemeVariant::Light)
            .colors
            .accent,
        (17, 17, 17),
        "the user light def shadows the built-in light palette"
    );
    assert_eq!(
        set.resolve(Some("Faerun"), ThemeVariant::Dark).colors,
        ThemeColors::faerun(),
        "the built-in dark base stays"
    );

    let set = theme_set(r##"themes { theme name="Faerun" { accent "#111111" } }"##);
    assert_eq!(
        set.resolve(Some("Faerun"), ThemeVariant::Dark)
            .colors
            .accent,
        (17, 17, 17)
    );
    assert_eq!(
        set.resolve(Some("Faerun"), ThemeVariant::Light).colors.bg,
        ThemeColors::faerun_light().bg,
        "the unshadowed built-in light palette still serves light terminals"
    );
}

#[test]
fn builtin_defs_cover_every_role_for_every_definition() {
    let builtins = ThemeDef::builtins();
    assert!(builtins.len() >= 16, "{}", builtins.len());
    for def in &builtins {
        assert_eq!(def.1.colors.len(), THEME_ROLES.len());
    }
    assert_eq!(builtins[0].0, "Faerun");
    assert_eq!(builtins[0].1.variant, None);
    assert_eq!(builtins[0].1.mode, ThemeVariant::Dark);
    assert_eq!(builtins[1].1.variant.as_deref(), Some("dark"));
    assert_eq!(builtins[1].1.mode, ThemeVariant::Dark);
    assert_eq!(builtins[2].1.variant.as_deref(), Some("light"));
    assert_eq!(builtins[2].1.mode, ThemeVariant::Light);
}

#[test]
fn faerun_keeps_the_renderer_identity_for_code_roles() {
    // The default theme's code roles are exactly the renderer palette's
    // historical constants, so enabling the synced renderer palette changes
    // nothing for the default look.
    assert_eq!(ThemeColors::faerun().code_keyword, (212, 175, 95));
    assert_eq!(ThemeColors::faerun().code_string, (160, 176, 118));
    assert_eq!(ThemeColors::faerun().code_type, (148, 160, 204));
    assert_eq!(ThemeColors::faerun().code_function, (176, 158, 122));
}

#[test]
fn code_roles_apply_and_default_to_faerun() {
    let set = theme_set(
        r##"
            themes {
                theme name="Nord" {
                    code-keyword "#111111"
                    code-string "#222222"
                    code-type "#333333"
                    code-function "#444444"
                }
            }
        "##,
    );
    let colors = set.resolve(Some("Nord"), ThemeVariant::Dark).colors;
    assert_eq!(colors.code_keyword, (17, 17, 17));
    assert_eq!(colors.code_string, (34, 34, 34));
    assert_eq!(colors.code_type, (51, 51, 51));
    assert_eq!(colors.code_function, (68, 68, 68));
    assert_eq!(
        colors.accent,
        ThemeColors::faerun().accent,
        "unspecified roles keep the Faerun values"
    );
}
