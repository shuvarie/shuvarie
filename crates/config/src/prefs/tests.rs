use super::*;
use crate::config_kdl;
use crate::*;

#[test]
fn ui_sidebar_pref_round_trips() {
    for (text, expected) in [
        ("", SidebarPref::Auto),
        ("ui { sidebar expanded }", SidebarPref::Expanded),
        ("ui { sidebar collapsed }", SidebarPref::Collapsed),
    ] {
        let parsed = config_kdl::from_kdl(text).unwrap();
        assert_eq!(parsed.ui.sidebar, expected, "text: {text:?}");
    }

    let mut config = Config::default();
    config.ui.sidebar = SidebarPref::Expanded;
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("sidebar expanded"), "body: {text}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);

    let config = Config::default();
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(!text.contains("sidebar"), "auto must be omitted: {text}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);
}

#[test]
fn ui_image_cell_size_round_trips() {
    let parsed = config_kdl::from_kdl("").unwrap();
    assert_eq!(parsed.ui.image.cell_size, None);
    let parsed = config_kdl::from_kdl("ui { image { cell-size 7 15 } }").unwrap();
    assert_eq!(parsed.ui.image.cell_size, Some((7, 15)));

    let mut config = Config::default();
    config.ui.image.cell_size = Some((9, 19));
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("cell-size 9 19"), "body: {text}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);

    assert!(
        !config_kdl::to_kdl(&Config::default())
            .unwrap()
            .contains("cell-size")
    );
}

#[test]
fn ui_image_protocol_round_trips() {
    let parsed = config_kdl::from_kdl("").unwrap();
    assert_eq!(parsed.ui.image.protocol, None);
    for (text, expected) in [
        (
            "ui { image { protocol halfblocks } }",
            ImageProtocol::Halfblocks,
        ),
        ("ui { image { protocol kitty } }", ImageProtocol::Kitty),
        ("ui { image { protocol Sixel } }", ImageProtocol::Sixel),
        (
            "ui { image { protocol \"iterm2\" } }",
            ImageProtocol::Iterm2,
        ),
    ] {
        let parsed = config_kdl::from_kdl(text).unwrap();
        assert_eq!(parsed.ui.image.protocol, Some(expected), "text: {text:?}");
    }

    let mut config = Config::default();
    config.ui.image.protocol = Some(ImageProtocol::Kitty);
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("protocol kitty"), "body: {text}");
    let parsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, config);

    // Unknown values error; the default never serializes the node.
    let err = config_kdl::from_kdl("ui { image { protocol chafa } }").unwrap_err();
    assert!(err.to_string().contains("protocol"), "unknown: {err}");
    assert!(
        !config_kdl::to_kdl(&Config::default())
            .unwrap()
            .contains("protocol")
    );
}

#[test]
fn ui_image_cell_size_rejects_bad_values() {
    assert!(config_kdl::from_kdl("ui { image { cell-size 8 } }").is_err());
    assert!(config_kdl::from_kdl("ui { image { cell-size 0 16 } }").is_err());
    assert!(config_kdl::from_kdl("ui { image { cell-size -8 16 } }").is_err());
    assert!(config_kdl::from_kdl("ui { image { cell-size 70000 16 } }").is_err());
    assert!(config_kdl::from_kdl("ui { image { cell-size 8 16.5 } }").is_err());
    assert!(config_kdl::from_kdl("ui { image { cell-size 8 16 } image { } }").is_err());
}

#[test]
fn image_protocol_detects_the_terminal_environment() {
    // Ghostty and kitty implement the kitty graphics protocol — the
    // preferred (higher-resolution) renderer on them.
    assert_eq!(
        ImageProtocol::detect_in(|name| match name {
            "TERM_PROGRAM" => Some("ghostty".into()),
            "TERM" => Some("xterm-ghostty".into()),
            _ => None,
        }),
        ImageProtocol::Kitty
    );
    assert_eq!(
        ImageProtocol::detect_in(|name| { (name == "KITTY_WINDOW_ID").then(|| "4".to_string()) }),
        ImageProtocol::Kitty
    );
    // Sixel families.
    for entries in [
        vec![("TERM_PROGRAM", "iTerm.app")],
        vec![("TERM_PROGRAM", "WezTerm")],
        vec![("KONSOLE_VERSION", "2508"), ("TERM", "xterm-256color")],
        vec![("TERM", "foot")],
        vec![("WT_SESSION", "x")],
    ] {
        let env = |name: &str| -> Option<String> {
            entries
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        };
        assert_eq!(ImageProtocol::detect_in(env), ImageProtocol::Sixel);
    }
    // tmux clamps first, even with a graphical outer terminal.
    assert_eq!(
        ImageProtocol::detect_in(|name: &str| match name {
            "TMUX" => Some("/tmux-0/default,3,7,0".into()),
            "TERM_PROGRAM" => Some("ghostty".into()),
            _ => None,
        }),
        ImageProtocol::Halfblocks
    );
    // No signals at all (and unknown programs) stay conservative.
    assert_eq!(
        ImageProtocol::detect_in(|_| None),
        ImageProtocol::Halfblocks
    );
    assert_eq!(
        ImageProtocol::detect_in(|name| { (name == "TERM_PROGRAM").then(|| "vscode".to_string()) }),
        ImageProtocol::Halfblocks
    );
}

#[test]
fn image_protocol_degrade_walks_the_priority_ladder() {
    use ImageProtocol as P;
    assert_eq!(P::Kitty.degrade(), Some(P::Sixel));
    assert_eq!(P::Sixel.degrade(), Some(P::Iterm2));
    assert_eq!(P::Iterm2.degrade(), Some(P::Halfblocks));
    assert_eq!(P::Halfblocks.degrade(), None, "the floor");
}

#[test]
fn ui_copy_on_select_round_trips() {
    let parsed = config_kdl::from_kdl("").unwrap();
    assert!(!parsed.ui.copy_on_select);
    let parsed = config_kdl::from_kdl("ui { copy-on-select #true }").unwrap();
    assert!(parsed.ui.copy_on_select);
    let parsed = config_kdl::from_kdl("ui { copy-on-select #false }").unwrap();
    assert!(!parsed.ui.copy_on_select);

    let mut config = Config::default();
    config.ui.copy_on_select = true;
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("copy-on-select #true"), "body: {text}");
    assert!(
        !config_kdl::to_kdl(&Config::default())
            .unwrap()
            .contains("copy-on-select")
    );
}

#[test]
fn ui_notify_defaults_to_toast_and_sound_on() {
    for text in ["", "ui { notify }", "ui { notify { } }"] {
        let parsed = config_kdl::from_kdl(text).unwrap();
        assert_eq!(parsed.ui.notify, NotifyPrefs::default(), "text: {text:?}");
    }
    let notify = NotifyPrefs::default();
    assert!(notify.toast, "the toast is on unless `disabled #true`");
    assert!(notify.sound, "the sound is on unless `sound #false`");
    assert!(
        notify.sound_file.is_none(),
        "an unset file keeps the platform's own list"
    );
    assert!(notify.error_sound_file.is_none());
}

/// A platform's preferred sounds are ordered: the failure sound is the
/// one its desktop would play, with the FreeDesktop theme behind it.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn the_linux_error_sound_prefers_ocean_then_freedesktop() {
    let position = |path: &str| DEFAULT_NOTIFY_ERROR_SOUNDS.iter().position(|p| *p == path);
    assert_eq!(
        position("/usr/share/sounds/ocean/stereo/dialog-error.oga"),
        Some(0),
        "KDE's Ocean error sound is tried first"
    );
    assert_eq!(
        position("/usr/share/sounds/freedesktop/stereo/dialog-error.oga"),
        Some(1),
        "the FreeDesktop error sound is the fallback"
    );
}

/// Every preferred sound is an absolute path: a relative one would be
/// resolved against whatever working directory the TUI was started in.
#[test]
fn preferred_sounds_are_absolute_paths() {
    for path in DEFAULT_NOTIFY_SOUNDS
        .iter()
        .chain(DEFAULT_NOTIFY_ERROR_SOUNDS)
    {
        let path = std::path::Path::new(path);
        assert!(path.is_absolute(), "not absolute: {}", path.display());
    }
}

#[test]
fn ui_notify_round_trips() {
    let text = r#"
            ui {
                notify {
                    disabled #true
                    sound #false
                    sound-file "~/.local/share/sounds/complete.oga"
                    error-sound-file "/opt/sounds/error.oga"
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert!(!parsed.ui.notify.toast);
    assert!(!parsed.ui.notify.sound);
    assert_eq!(
        parsed.ui.notify.sound_file,
        Some(PathBuf::from("~/.local/share/sounds/complete.oga"))
    );
    assert_eq!(
        parsed.ui.notify.error_sound_file,
        Some(PathBuf::from("/opt/sounds/error.oga"))
    );

    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(text.contains("disabled #true"), "body: {text}");
    assert!(text.contains("sound #false"), "body: {text}");
    assert!(
        text.contains("sound-file \"~/.local/share/sounds/complete.oga\""),
        "body: {text}"
    );
    assert!(
        text.contains("error-sound-file \"/opt/sounds/error.oga\""),
        "body: {text}"
    );
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed.ui.notify, reparsed.ui.notify);

    // an all-default settings block serializes to nothing
    assert!(
        !config_kdl::to_kdl(&Config::default())
            .unwrap()
            .contains("notify")
    );
}

/// The sound defaults on, so a bare `sound` (or `sound #true`) is already
/// the default and `sound #false` is the off spelling — which is what a
/// config that turns it off serializes to.
#[test]
fn ui_notify_sound_switch_spells_on_and_off() {
    let parsed = config_kdl::from_kdl("ui { notify { sound } }").unwrap();
    assert!(parsed.ui.notify.sound);
    assert!(parsed.ui.notify.toast, "`sound` alone keeps the toast on");
    assert!(
        !config_kdl::to_kdl(&parsed).unwrap().contains("notify"),
        "the bare switch is the default, so nothing is written"
    );

    assert!(
        config_kdl::from_kdl("ui { notify { sound #true } }")
            .unwrap()
            .ui
            .notify
            .sound
    );

    let parsed = config_kdl::from_kdl("ui { notify { sound #false } }").unwrap();
    assert!(!parsed.ui.notify.sound);
    assert!(parsed.ui.notify.toast, "`sound #false` keeps the toast on");
    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(text.contains("sound #false"), "body: {text}");
    assert!(!text.contains("disabled"), "body: {text}");
    // The switch is off but no path was configured: the defaults stand.
    assert!(!text.contains("sound-file"), "body: {text}");
    assert_eq!(
        parsed.ui.notify,
        config_kdl::from_kdl(&text).unwrap().ui.notify
    );
}

/// `sound` takes only a boolean: a string is a config error rather than a
/// silently ignored argument.
#[test]
fn ui_notify_sound_rejects_a_non_boolean_argument() {
    for text in [
        "ui { notify { sound \"yes\" } }",
        "ui { notify { sound 1 } }",
    ] {
        let error = config_kdl::from_kdl(text).unwrap_err();
        assert!(error.to_string().contains("a boolean"), "{text}\n{error}");
    }
    let error = config_kdl::from_kdl("ui { notify { sound on=#true } }").unwrap_err();
    assert!(error.to_string().contains("takes no properties"), "{error}");
}

#[test]
fn ui_notify_parses_toggle_spellings() {
    let toast = |text: &str| config_kdl::from_kdl(text).unwrap().ui.notify.toast;
    assert!(toast("ui { notify { disabled #false } }"));
    assert!(!toast("ui { notify { disabled #true } }"));
    assert!(!toast("ui { notify { enabled #false } }"));
    assert!(toast("ui { notify { enabled #true } }"));
    // The bare form is inert and keeps the default.
    assert!(toast("ui { notify { disabled } }"));
}

#[test]
fn ui_notify_rejects_bad_values() {
    for text in [
        "ui { notify \"x\" }",
        "ui { notify { nope } }",
        "ui { notify { sound { x } } }",
        "ui { notify { sound-file 3 } }",
        "ui { notify { sound-file \"  \" } }",
        "ui { notify { error-sound-file \"\" } }",
        "ui { notify { sound-file \"a\" sound-file \"b\" } }",
        "ui { notify { disabled #true enabled #true } }",
    ] {
        assert!(
            config_kdl::from_kdl(text).is_err(),
            "expected an error for: {text}"
        );
    }
}

#[test]
fn attachments_section_round_trips() {
    for text in ["attachments { }", ""] {
        let parsed = config_kdl::from_kdl(text).unwrap();
        assert_eq!(parsed.attachments, AttachmentsConfig::default());
    }
    let parsed = config_kdl::from_kdl(
        "attachments {\n max-images 4\n image-budget 8\n image-edge 1024\n \
             office-converter \"soffice\"\n clipboard-command \"wl-paste --type image/png\"\n}",
    )
    .unwrap();
    assert_eq!(parsed.attachments.max_images, 4);
    assert_eq!(parsed.attachments.image_budget, 8);
    assert_eq!(parsed.attachments.image_edge, 1024);
    assert_eq!(
        parsed.attachments.office_converter.as_deref(),
        Some("soffice")
    );
    assert_eq!(
        parsed.attachments.clipboard_command.as_deref(),
        Some("wl-paste --type image/png")
    );

    let mut config = Config::default();
    config.attachments.image_budget = 32;
    config.attachments.office_converter = Some("/usr/bin/soffice".into());
    config.attachments.clipboard_command = Some("pngpaste -".into());
    let text = config_kdl::to_kdl(&config).unwrap();
    assert!(text.contains("image-budget 32"), "body: {text}");
    assert!(
        text.contains("office-converter \"/usr/bin/soffice\""),
        "body: {text}"
    );
    assert!(
        text.contains("clipboard-command \"pngpaste -\""),
        "body: {text}"
    );
    // an all-default settings section serializes to nothing
    assert!(
        !config_kdl::to_kdl(&Config::default())
            .unwrap()
            .contains("attachments")
    );
}

#[test]
fn attachments_section_rejects_bad_values() {
    for text in [
        "attachments { max-images 0 }",
        "attachments { max-images 129 }",
        "attachments { max-images -1 }",
        "attachments { image-budget 0 }",
        "attachments { image-budget 4097 }",
        "attachments { image-edge 31 }",
        "attachments { image-edge 8001 }",
        "attachments { office-converter \" \" }",
        "attachments { clipboard-command \"  \" }",
        "attachments { nope 3 }",
        "attachments { max-images 2 max-images 3 }",
        "attachments \"soffice\"",
    ] {
        assert!(config_kdl::from_kdl(text).is_err(), "text: {text}");
    }
}

#[test]
fn ui_title_defaults_to_builtin_names() {
    for text in [
        "",
        "ui { title }",
        "ui { title { } }",
        "ui { title { llm { } } }",
    ] {
        let parsed = config_kdl::from_kdl(text).unwrap();
        assert_eq!(parsed.ui.title, TitleConfig::default(), "text: {text:?}");
    }
    assert_eq!(TitleConfig::default().max_chars, 30);
    assert!(!TitleConfig::default().auto_gen);
}

#[test]
fn ui_title_max_chars_property() {
    let parsed = config_kdl::from_kdl("ui { title max-chars=12 { } }").unwrap();
    assert_eq!(parsed.ui.title.max_chars, 12);
    assert!(!parsed.ui.title.auto_gen);
    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(text.contains("max-chars=12"), "body: {text}");
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn ui_title_auto_gen_round_trips() {
    let text = r#"
            ui {
                title {
                    auto-gen
                    llm {
                        provider "Openai"
                        model "gpt-5.6-luna"
                        system-prompt """
                        You name sessions.
                        """
                    }
                }
            }
        "#;
    let parsed = config_kdl::from_kdl(text).unwrap();
    assert!(parsed.ui.title.auto_gen);
    assert_eq!(parsed.ui.title.provider.as_deref(), Some("Openai"));
    assert_eq!(parsed.ui.title.model.as_deref(), Some("gpt-5.6-luna"));
    assert!(
        parsed
            .ui
            .title
            .system_prompt
            .as_deref()
            .unwrap()
            .contains("You name sessions.")
    );

    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(text.contains("auto-gen"), "body: {text}");
    assert!(text.contains("llm"), "body: {text}");
    assert!(text.contains("system-prompt"), "body: {text}");
    assert!(text.contains("provider"), "body: {text}");
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn ui_title_llm_settings_without_auto_gen() {
    // `llm` alone is only a settings block: LLM drafting stays off.
    let parsed = config_kdl::from_kdl("ui { title { llm { model \"gpt-5-nano\" } } }").unwrap();
    assert_eq!(
        parsed.ui.title,
        TitleConfig {
            auto_gen: false,
            model: Some("gpt-5-nano".to_string()),
            ..TitleConfig::default()
        }
    );
    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(text.contains("llm"), "body: {text}");
    assert!(!text.contains("auto-gen"), "body: {text}");
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn ui_title_max_chars_with_auto_gen_round_trips() {
    let parsed = config_kdl::from_kdl("ui { title max-chars=40 { auto-gen } }").unwrap();
    assert_eq!(
        parsed.ui.title,
        TitleConfig {
            max_chars: 40,
            auto_gen: true,
            ..TitleConfig::default()
        }
    );
    let text = config_kdl::to_kdl(&parsed).unwrap();
    assert!(text.contains("max-chars=40"), "body: {text}");
    assert!(text.contains("auto-gen"), "body: {text}");
    let reparsed = config_kdl::from_kdl(&text).unwrap();
    assert_eq!(parsed, reparsed);
}

#[test]
fn ui_title_parse_errors() {
    let cases: &[(&str, &str)] = &[
        ("ui { title { bogus } }", "unknown node `bogus` in `title`"),
        (
            "ui { title { llm { bogus \"x\" } } }",
            "unknown node `bogus` in `llm`",
        ),
        ("ui { title { auto-gen \"yes\" } }", "a boolean"),
        ("ui { title { auto-gen { x } } }", "takes no children"),
        (
            "ui { title { auto-gen\n    auto-gen\n} }",
            "duplicate `auto-gen`",
        ),
        ("ui { title { llm\n    llm\n} }", "duplicate `llm`"),
        ("ui { title wrong=\"x\" { } }", "unknown property `wrong`"),
        ("ui { title 42 { } }", "takes no positional arguments"),
        ("ui { title max-chars=0 { } }", "greater than zero"),
        ("ui { title max-chars=\"30\" { } }", "an integer"),
        ("ui { title max-chars=-1 { } }", "out of range"),
        ("ui { title { llm 42 } }", "takes no positional arguments"),
        (
            "ui { title { llm { system-prompt \"\" } } }",
            "must not be empty",
        ),
    ];
    for (text, expected) in cases {
        let error = config_kdl::from_kdl(text).unwrap_err();
        assert!(error.to_string().contains(expected), "{text}\n{error}");
    }
}
