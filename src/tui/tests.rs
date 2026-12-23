use super::*;

#[test]
fn sync_window_title_writes_only_on_change() {
    let mut out = Vec::new();
    let mut last = String::new();

    sync_window_title(&mut out, &mut last, "Shuvarie").unwrap();
    assert!(!out.is_empty());
    assert_eq!(last, "Shuvarie");

    let unchanged = out.len();
    sync_window_title(&mut out, &mut last, "Shuvarie").unwrap();
    assert_eq!(out.len(), unchanged);

    sync_window_title(&mut out, &mut last, "Shuvarie — fix the bug").unwrap();
    assert!(out.len() > unchanged);
    assert_eq!(last, "Shuvarie — fix the bug");
}

/// The countdown must not be starved by the faster wakes that redraw the
/// same loop: while a turn runs the spinner is due every ~70 ms, so a
/// deadline re-derived on each draw (`now + PEAK_REFRESH`) would never
/// elapse and the line would stay frozen for the whole turn.
#[test]
fn peak_wake_deadline_is_anchored_while_a_schedule_is_installed() {
    let interval = Duration::from_secs(15);
    let start = Instant::now();

    let armed = arm_peak_wake(start, Some(interval), None);
    assert_eq!(armed, Some(start + interval));

    // A spinner frame 70 ms later redraws and re-arms: the pending
    // deadline survives instead of sliding forward.
    let spinner_frame = start + Duration::from_millis(70);
    assert_eq!(
        arm_peak_wake(spinner_frame, Some(interval), armed),
        armed,
        "a faster wake must not push the countdown's deadline back"
    );

    // Once the deadline fires the loop clears it and the next draw arms a
    // fresh interval from the draw.
    let fired = start + interval;
    assert_eq!(
        arm_peak_wake(fired, Some(interval), None),
        Some(fired + interval)
    );

    // A model with no peak windows withdraws the schedule: no wake at all,
    // even if a deadline was already armed.
    assert_eq!(arm_peak_wake(fired, None, armed), None);
}

#[test]
fn notify_escape_carries_the_body_and_drops_control_characters() {
    assert_eq!(
        escape::notify("Shuvarie — Fix the login bug"),
        "\x1b]9;Shuvarie — Fix the login bug\x1b\\"
    );
    // A BEL or ESC would end the sequence early (or smuggle another one
    // in) and a line break would split the single-line toast, so control
    // characters go and line breaks become spaces.
    assert_eq!(
        escape::notify("a\x07b\x1bc\nde\rfg\thi"),
        "\x1b]9;abc de fg hi\x1b\\"
    );
    // ConEmu's `9;4`/`9;9` share OSC 9, so a payload that starts with a
    // digit is made unambiguous rather than parsed as progress or cwd.
    assert_eq!(escape::notify("4;50%"), "\x1b]9; 4;50%\x1b\\");
}

#[test]
fn keyboard_protocol_probe_sequences() {
    assert_eq!(escape::QUERY_KITTY_FLAGS.to_string(), "\x1b[?u");
    // The modifyOtherKeys request is built from termina's typed
    // key-modifier resource command; the bytes must match xterm's
    // `CSI > 4 ; Pv m` exactly for tmux to act on it.
    assert_eq!(
        escape::REQUEST_MODIFY_OTHER_KEYS_LEVEL1.to_string(),
        "\x1b[>4;1m"
    );
    assert_eq!(
        escape::REQUEST_MODIFY_OTHER_KEYS_LEVEL2.to_string(),
        "\x1b[>4;2m"
    );
    assert_eq!(escape::RESET_MODIFY_OTHER_KEYS, "\x1b[>4n");
    assert_eq!(escape::QUERY_CELL_SIZE_PX.to_string(), "\x1b[16t");
}

#[test]
fn theme_notifications_toggle_the_contour_mode() {
    assert_eq!(
        escape::ENABLE_THEME_NOTIFICATIONS.to_string(),
        "\x1b[?2031h"
    );
    assert_eq!(
        escape::DISABLE_THEME_NOTIFICATIONS.to_string(),
        "\x1b[?2031l"
    );
}

#[test]
fn tmux_asks_for_modify_other_keys_level_two() {
    // Level 2 is what makes tmux send Ctrl+M as CSI-u instead of CR, so it
    // is only requested once the keys are known to come back that way.
    assert_eq!(modify_other_keys_request(true).to_string(), "\x1b[>4;2m");
    // Everything else keeps level 1: extended keys use the xterm format
    // termina drops, so level 2 would only break Ctrl+C for no gain.
    assert_eq!(modify_other_keys_request(false).to_string(), "\x1b[>4;1m");
}

#[test]
fn tmux_level_two_needs_the_csi_u_format() {
    // The option value that makes tmux send Ctrl+M as CSI-u instead of CR.
    assert!(tmux_format_is_csi_u(Some("csi-u")));
    // `xterm` (the default format) encodes extended keys as
    // `CSI 27 ; mod ; code ~`, which termina drops.
    assert!(!tmux_format_is_csi_u(Some("xterm")));
    // tmux older than the option, or an answer we could not read: the
    // format is unknown, so the level stays 1.
    assert!(!tmux_format_is_csi_u(None));
}

#[test]
fn tmux_level_two_ctrl_m_parses_as_a_control_chord() {
    use termina::event::{KeyCode, Modifiers};

    // What tmux 3.5+ sends for Ctrl+M once `CSI > 4;2m` is requested; the
    // legacy CR it sends at level 1 carries no CONTROL modifier.
    let mut parser = termina::Parser::default();
    parser.parse(b"\x1b[109;5u", false);
    match parser.pop() {
        Some(TerminalEvent::Key(key)) => {
            assert_eq!(key.code, KeyCode::Char('m'));
            assert!(key.modifiers.contains(Modifiers::CONTROL));
        }
        other => panic!("expected a Ctrl+M key event, got {other:?}"),
    }
}

#[test]
fn cell_size_report_matches_only_the_cell_size_response() {
    let report = TerminalEvent::Csi(Csi::Window(Box::new(
        Window::ReportCellSizePixelsResponse {
            width: Some(9),
            height: Some(18),
        },
    )));
    assert!(cell_size_report(&report));
    let other = TerminalEvent::Csi(Csi::Window(Box::new(Window::ReportWindowState)));
    assert!(!cell_size_report(&other));
}

/// Closing a tab has to end its branch stream, because that is what drops the
/// `.git/HEAD` watch the stream owns: `BranchWatch::next` parks rather than
/// resolving a closed channel, so nothing else would ever end it.
///
/// The watch here is on a directory that is not a repository, so it produces
/// no wakeups at all — which is the shape of the leak: a tab whose watch never
/// fires still holds an inotify subscription until the run ends.
#[tokio::test]
async fn a_closed_tabs_branch_stream_ends_and_releases_its_watch() {
    let dir = tempfile::TempDir::new().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut wakes = branch_wakes(
        TabId::new(7),
        git_watch::BranchWatch::start(dir.path()),
        stopped,
    );

    // While the tab lives the stream stays open and silent: an idle watch
    // wakes for nothing, and yielding `None` here would retire a live tab's.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), wakes.next())
            .await
            .is_err(),
        "an idle watch must not end the stream"
    );

    // Dropping the signal is what `Cores::close` does.
    drop(stop);

    assert!(
        tokio::time::timeout(Duration::from_millis(50), wakes.next())
            .await
            .expect("the stream ends once the tab closes")
            .is_none(),
        "a closed tab's stream yields `None`, so `SelectAll` retires it"
    );
}

/// The stream still reports wakeups while the tab is open — the stop signal
/// must not swallow the wakes it was added beside.
#[tokio::test]
async fn an_open_tabs_branch_stream_still_reports_wakeups() {
    use super::workspace::testing::seed_git_repo;

    let dir = tempfile::TempDir::new().unwrap();
    seed_git_repo(dir.path(), "main");
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut wakes = branch_wakes(
        TabId::new(3),
        git_watch::BranchWatch::start(dir.path()),
        stopped,
    );

    // Let the platform watch register before the write (FSEvents starts its
    // stream asynchronously).
    tokio::time::sleep(Duration::from_millis(250)).await;
    std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/other\n").expect("switch branch");

    // A checkout elsewhere rewrites HEAD; the watcher wakes the stream.
    let woken = tokio::time::timeout(Duration::from_secs(10), wakes.next()).await;
    assert_eq!(
        woken.expect("a rewritten HEAD wakes the stream"),
        Some(TabId::new(3))
    );

    // The stream outlives the wakeup, still owned by its tab. One write can
    // raise more than one notify event, so the next yield may be another
    // wakeup (or nothing at all) — what must never happen is the end of the
    // stream, which is the stop signal's job alone.
    assert!(!stop.is_closed(), "the tab is still open");
    match tokio::time::timeout(Duration::from_millis(50), wakes.next()).await {
        // Nothing further to report: the stream is still waiting.
        Err(_) => {}
        // A second event for the same write, still tagged correctly.
        Ok(Some(tab)) => assert_eq!(tab, TabId::new(3)),
        Ok(None) => panic!("only the stop signal may end a live tab's stream"),
    }
}
