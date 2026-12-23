use super::tests::{content_row_text, draw};
use super::*;
use shuvarie_core::attachments::AttachmentProbe;
use termina::event::KeyCode;

fn type_text(screen: &mut SessionScreen, text: &str) {
    for ch in text.chars() {
        screen.update(SessionMessage::Text(TextAreaMessage::Input(ch)));
    }
}

fn key(screen: &SessionScreen, code: KeyCode) -> Option<SessionMessage> {
    screen.map_event(&termina::event::KeyEvent::new(
        code,
        termina::event::Modifiers::NONE,
    ))
}

#[test]
fn a_pending_attachment_is_probed_and_renders_a_chip() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Attach {
        path: "plan.pdf".into(),
    });
    // The strip's probe round-trips once for the new path set.
    let deferred = screen.take_deferred_effects();
    let probe_token = match deferred.last() {
        Some(SessionEffect::ProbeAttachments { token, paths }) => {
            assert_eq!(paths, &["plan.pdf".to_string()]);
            *token
        }
        other => panic!("expected the probe last: {other:?}"),
    };
    assert_eq!(screen.pending.len(), 1);
    assert!(screen.pending[0].probe.is_none());
    // The reply fills the strip with chips.
    screen.update(SessionMessage::AttachmentsProbed {
        token: probe_token,
        items: vec![AttachmentProbe {
            kind: Some(shuvarie_llm::AttachmentKind::Document),
            size: Some(4096),
            error: None,
        }],
    });
    assert_eq!(
        screen.pending[0].probe.as_ref().unwrap().kind,
        Some(shuvarie_llm::AttachmentKind::Document)
    );
    // A stale reply (an older token) never clobbers it.
    screen.update(SessionMessage::AttachmentsProbed {
        token: 0,
        items: vec![AttachmentProbe {
            kind: None,
            size: None,
            error: Some("missing file".into()),
        }],
    });
    assert!(screen.pending[0].probe.as_ref().unwrap().error.is_none());
    // The chip line renders above the input (its own row).
    let buf = draw(&mut screen, 100, 30);
    let chip_rows = (0..buf.area().height)
        .filter(|y| content_row_text(&buf, *y).contains("plan.pdf"))
        .count();
    assert!(chip_rows > 0, "the chip renders somewhere");
    // The composer text carries no attachments any more: an `@path` typed
    // into the buffer is prose, and the pending set is untouched by it.
    screen.take_deferred_effects();
    type_text(&mut screen, "look at @plan.pdf");
    assert_eq!(
        screen.pending.len(),
        1,
        "an `@path` in the buffer attaches nothing"
    );
    assert!(
        screen.take_deferred_effects().is_empty(),
        "nothing new to probe"
    );
}

#[test]
fn a_pasted_file_path_becomes_a_dropped_attachment_and_is_probed() {
    let dir = tempfile::tempdir().unwrap();
    let shot = dir.path().join("Screenshot 2026-05-27 at 13.37.31.png");
    std::fs::write(&shot, b"\x89PNG\r\n\x1a\n").unwrap();
    let shot = shot.to_string_lossy().to_string();
    let mut screen = SessionScreen::new();
    // A bracketed paste that decodes to a dropped screenshot path (the
    // backslash escapes are what most terminals wrap the spaces in).
    let payload = shot.replace(' ', "\\ ");
    let Some(SessionMessage::PastedPath { text, path }) = screen.map_paste(&payload) else {
        panic!("the drop decodes to a path");
    };
    assert_eq!(path, shot);
    assert_eq!(
        text, payload,
        "the raw payload rides along for the fallback"
    );
    screen.update(SessionMessage::PastedPath { text, path });
    assert_eq!(screen.pending.len(), 1);
    assert_eq!(screen.pending[0].origin, PendingOrigin::Dropped);
    // The chip is the file name, not the whole temp path.
    assert_eq!(
        screen.pending[0].label(),
        "Screenshot 2026-05-27 at 13.37.31.png"
    );
    // The structural attach still queues a probe for the strip.
    let deferred = screen.take_deferred_effects();
    assert!(matches!(
        deferred.last(),
        Some(SessionEffect::ProbeAttachments { paths, .. }) if paths == &[shot]
    ));
    // The buffer text is untouched: a drop is not text.
    assert!(screen.input.buffer.value.is_empty());
    // A second drop of the same file is a no-op.
    let again = dir
        .path()
        .join("Screenshot 2026-05-27 at 13.37.31.png")
        .to_string_lossy()
        .to_string();
    screen.update(SessionMessage::PastedPath {
        text: again.clone(),
        path: again,
    });
    assert_eq!(screen.pending.len(), 1, "deduped by path");
    assert!(screen.input.buffer.value.is_empty(), "still not text");
}

#[test]
fn a_pasted_path_that_is_not_a_file_pastes_as_text() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("shots")).unwrap();
    let payloads = [
        // Path-shaped, but a directory: a path, not a file.
        dir.path().join("shots").to_string_lossy().to_string(),
        // Path-shaped, but nothing is there.
        dir.path().join("gone.png").to_string_lossy().to_string(),
    ];
    for payload in payloads {
        let mut screen = SessionScreen::new();
        let Some(SessionMessage::PastedPath { text, path }) = screen.map_paste(&payload) else {
            panic!("{payload} is path-shaped");
        };
        screen.update(SessionMessage::PastedPath { text, path });
        assert!(screen.pending.is_empty(), "no chip for {payload}");
        assert!(
            screen.take_deferred_effects().is_empty(),
            "nothing to probe for {payload}"
        );
        assert_eq!(screen.input.buffer.value, payload, "the payload was text");
    }
}

#[test]
fn prose_paste_stays_text() {
    let screen = SessionScreen::new();
    assert!(matches!(
        screen.map_paste("just some prose"),
        Some(SessionMessage::Text(TextAreaMessage::Paste(text))) if text == "just some prose"
    ));
}

#[test]
fn a_slash_argument_paste_is_never_a_dropped_file() {
    let mut screen = SessionScreen::new();
    // `/new` stays available without a session (unlike `/export`).
    type_text(&mut screen, "/new");
    assert!(screen.slash.active(), "the menu is open on `/new`");
    assert!(matches!(
        screen.map_paste("/tmp/out.json"),
        Some(SessionMessage::Text(TextAreaMessage::Paste(text))) if text == "/tmp/out.json"
    ));
}

#[test]
fn clipboard_attach_holds_a_preprobed_dropped_attachment() {
    let mut screen = SessionScreen::new();
    // Ctrl+Shift+V / Alt+Shift+V ask for a clipboard read.
    let ctrl_shift_v = termina::event::KeyEvent::new(
        KeyCode::Char('v'),
        termina::event::Modifiers::CONTROL | termina::event::Modifiers::SHIFT,
    );
    assert!(matches!(
        screen.map_event(&ctrl_shift_v),
        Some(SessionMessage::AttachClipboard)
    ));
    let alt_shift_v = termina::event::KeyEvent::new(
        KeyCode::Char('v'),
        termina::event::Modifiers::ALT | termina::event::Modifiers::SHIFT,
    );
    assert!(matches!(
        screen.map_event(&alt_shift_v),
        Some(SessionMessage::AttachClipboard)
    ));
    // Plain Ctrl+V stays the half-page scroll.
    assert!(matches!(
        screen.map_event(&termina::event::KeyEvent::new(
            KeyCode::Char('v'),
            termina::event::Modifiers::CONTROL
        )),
        Some(SessionMessage::Chat(ChatMessage::ScrollHalfPageDown))
    ));
    // The core's staged image arrives as a pre-probed dropped attachment.
    screen.update(SessionMessage::ClipboardAttached {
        path: "/tmp/shuvarie-paste-1-2/clipboard.png".into(),
        probe: AttachmentProbe {
            kind: Some(shuvarie_llm::AttachmentKind::Image),
            size: Some(2048),
            error: None,
        },
    });
    assert_eq!(screen.pending.len(), 1);
    assert_eq!(screen.pending[0].origin, PendingOrigin::Dropped);
    assert_eq!(
        screen.pending[0].probe.as_ref().unwrap().kind,
        Some(shuvarie_llm::AttachmentKind::Image)
    );
    // The chip shows the file name, not the whole temp path.
    assert_eq!(screen.pending[0].label(), "clipboard.png");
}

#[test]
fn send_carries_every_pending_attachment() {
    let mut screen = SessionScreen::new();
    type_text(&mut screen, "hi");
    screen.push_pending("docs/plan.pdf".into(), PendingOrigin::Picked, None);
    screen.update(SessionMessage::Attach {
        path: "/tmp/dropped shot.png".into(),
    });
    let effect = screen
        .update(SessionMessage::Text(TextAreaMessage::Submit))
        .expect("a send");
    match effect {
        SessionEffect::SendMessage {
            content,
            attachments,
            ..
        } => {
            assert_eq!(content, "hi", "the prompt text carries no paths");
            assert_eq!(
                attachments,
                vec![
                    "docs/plan.pdf".to_string(),
                    "/tmp/dropped shot.png".to_string()
                ]
            );
        }
        other => panic!("expected a send: {other:?}"),
    }
    assert!(screen.pending.is_empty(), "a submit clears the pending set");
}

#[test]
fn the_attach_command_opens_the_finder_and_keeps_the_pending_chips() {
    let mut screen = SessionScreen::new();
    screen.update(SessionMessage::Attach {
        path: "plan.pdf".into(),
    });
    screen.take_deferred_effects();
    type_text(&mut screen, "/attach docs");
    // The command asks the app to open the picker over `docs`; the buffer
    // is consumed and the pending chip survives (the picker adds to the
    // strip, it never replaces it).
    let effect = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    assert!(
        matches!(
            &effect,
            Some(SessionEffect::OpenAttachFinder { dir: Some(dir) }) if dir == "docs"
        ),
        "{effect:?}"
    );
    assert!(screen.input.buffer.value.is_empty());
    assert_eq!(screen.pending.len(), 1, "the chip is still attached");
    assert!(
        screen.take_deferred_effects().is_empty(),
        "no probe is re-issued for an unchanged set"
    );
}

#[test]
fn a_finder_pick_becomes_a_probed_pending_attachment() {
    let mut screen = SessionScreen::new();
    // The app's picker hands its choice to the composer.
    screen.attach_picked("docs/plan.pdf".into());
    assert_eq!(screen.pending.len(), 1);
    assert_eq!(screen.pending[0].path, "docs/plan.pdf");
    assert_eq!(screen.pending[0].origin, PendingOrigin::Picked);
    // The pick is probed for the strip, whose chip shows the picked path.
    let deferred = screen.take_deferred_effects();
    assert!(matches!(
        deferred.as_slice(),
        [SessionEffect::ProbeAttachments { paths, .. }]
            if paths == &["docs/plan.pdf".to_string()]
    ));
    assert_eq!(screen.pending[0].label(), "docs/plan.pdf");
    // A repeat pick of the same file is a no-op (no duplicate chip).
    screen.attach_picked("docs/plan.pdf".into());
    assert_eq!(screen.pending.len(), 1);
    assert!(screen.take_deferred_effects().is_empty());
}

#[test]
fn the_manage_command_opens_the_dialog_and_keeps_the_pending_chips() {
    let mut screen = SessionScreen::new();
    screen.attach_picked("docs/plan.pdf".into());
    screen.take_deferred_effects();
    type_text(&mut screen, "/manage-attachments");
    // The dialog edits the strip rather than sending a turn, so the submit
    // must hand the chips back and dispatch the builtin like a menu launch.
    let effect = screen.update(SessionMessage::Text(TextAreaMessage::Submit));
    assert!(
        matches!(
            effect,
            Some(SessionEffect::RunCommand {
                action: CommandRef::Builtin(CommandAction::ManageAttachments),
                args: None
            })
        ),
        "{effect:?}"
    );
    assert_eq!(screen.pending.len(), 1, "the chip is still attached");
    assert!(
        screen.take_deferred_effects().is_empty(),
        "no probe is re-issued for an unchanged set"
    );
    // A launch from the inline menu follows the same rule.
    type_text(&mut screen, "/manage-attachments");
    assert!(screen.slash.active(), "the menu is open on the alias");
    let launch = screen.update(SessionMessage::Slash(SlashMessage::Run));
    assert!(
        matches!(
            launch,
            Some(SessionEffect::RunCommand {
                action: CommandRef::Builtin(CommandAction::ManageAttachments),
                args: None
            })
        ),
        "{launch:?}"
    );
    assert_eq!(screen.pending.len(), 1, "the menu launch keeps the chip");
}

#[test]
fn the_strip_can_be_reordered_and_trimmed_in_place() {
    let mut screen = SessionScreen::new();
    for path in ["a.md", "b.md", "c.md"] {
        screen.attach_picked(path.into());
    }
    screen.take_deferred_effects();
    // A reorder is a send-order change: the new order is what the prompt
    // will carry, and the set is re-probed under a fresh token so a reply
    // to the old order can never land on the wrong chip.
    assert!(screen.move_attachment(2, 0));
    assert_eq!(
        screen.pending_paths(),
        vec!["c.md".to_string(), "a.md".to_string(), "b.md".to_string()]
    );
    assert!(matches!(
        screen.take_deferred_effects().as_slice(),
        [SessionEffect::ProbeAttachments { paths, .. }]
            if paths == &["c.md".to_string(), "a.md".to_string(), "b.md".to_string()]
    ));
    // Removing a row re-probes the rest, and out-of-range edits are no-ops.
    assert!(screen.remove_attachment(1));
    assert_eq!(
        screen.pending_paths(),
        vec!["c.md".to_string(), "b.md".to_string()]
    );
    assert!(matches!(
        screen.take_deferred_effects().as_slice(),
        [SessionEffect::ProbeAttachments { paths, .. }]
            if paths == &["c.md".to_string(), "b.md".to_string()]
    ));
    assert!(!screen.remove_attachment(2));
    assert!(!screen.move_attachment(1, 1));
    assert!(!screen.move_attachment(0, 5));
    assert_eq!(
        screen.pending_paths(),
        vec!["c.md".to_string(), "b.md".to_string()]
    );
    // The last two removals re-probe the surviving path once, then leave an
    // empty strip that asks the core for nothing at all.
    assert!(screen.remove_attachment(0));
    assert!(matches!(
        screen.take_deferred_effects().as_slice(),
        [SessionEffect::ProbeAttachments { paths, .. }] if paths == &["b.md".to_string()]
    ));
    assert!(screen.remove_attachment(0));
    assert!(screen.pending_attachments().is_empty());
    assert!(screen.take_deferred_effects().is_empty());
}

#[test]
fn viewer_opens_through_the_images_slash_command() {
    let mut screen = SessionScreen::new();
    screen.input.width.set(40);
    // Tab with an empty composer no longer opens the viewer: the command
    // owns that entry point, and Tab now shifts focus into the chat.
    assert!(matches!(
        key(&screen, KeyCode::Tab),
        Some(SessionMessage::Focus(FocusMessage::Chat))
    ));
    // The command routes to the viewer through the builtin action.
    screen.input.buffer.set("/images");
    assert!(matches!(
        screen.update(SessionMessage::Text(TextAreaMessage::Submit)),
        Some(SessionEffect::RunCommand {
            action: CommandRef::Builtin(CommandAction::Images),
            args: None
        })
    ));
    // No images yet: the menu entry is hidden, opening is a no-op with a
    // status notice explaining why.
    assert!(
        screen
            .update(SessionMessage::OpenMediaViewer { sha: None })
            .is_none()
    );
    assert_eq!(
        screen.status.as_deref(),
        Some("No images attached in this session")
    );
    assert!(!screen.slash.available(CommandAction::Images));
    // TurnStarted delivers a turn with an image (the session-side path).
    screen.update(SessionMessage::TurnStarted {
        content: "look".into(),
        attachments: vec![shuvarie_llm::Attachment {
            kind: shuvarie_llm::AttachmentKind::Image,
            name: "shot.png".into(),
            media_type: "image/png".into(),
            size: 2048,
            sha256: "sha_x".into(),
        }],
        steered: false,
    });
    assert!(screen.chat.has_images());
    assert!(screen.slash.available(CommandAction::Images));
    // Opening returns the viewer effect with the gallery and sha.
    match screen.update(SessionMessage::OpenMediaViewer {
        sha: Some("sha_x".into()),
    }) {
        Some(SessionEffect::OpenMediaViewer { items, selected }) => {
            assert_eq!(items, vec![("sha_x".to_string(), "shot.png".to_string())]);
            assert_eq!(selected.as_deref(), Some("sha_x"));
        }
        other => panic!("expected the open effect: {other:?}"),
    }
}
