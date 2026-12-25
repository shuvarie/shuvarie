use super::*;

pub(super) fn init_terminal(terminal: &mut PlatformTerminal) -> io::Result<()> {
    write!(
        terminal,
        "{}{}{}{}{}{}{}",
        escape::ENTER_ALTERNATE_SCREEN,
        escape::ENABLE_MOUSE,
        escape::ENABLE_SGR_MOUSE,
        escape::ENABLE_KITTY_KEYBOARD,
        escape::ENABLE_BRACKETED_PASTE,
        escape::ENABLE_THEME_NOTIFICATIONS,
        escape::push_window_title()
    )?;
    terminal.flush()?;
    Ok(())
}

pub(super) fn deinit_terminal(
    terminal: &mut PlatformTerminal,
    reset_modify_other_keys: bool,
) -> io::Result<()> {
    write!(
        terminal,
        "{}{}{}{}{}{}{}{}",
        escape::DISABLE_KITTY_KEYBOARD,
        if reset_modify_other_keys {
            escape::RESET_MODIFY_OTHER_KEYS
        } else {
            ""
        },
        escape::DISABLE_SGR_MOUSE,
        escape::DISABLE_MOUSE,
        escape::DISABLE_BRACKETED_PASTE,
        escape::DISABLE_THEME_NOTIFICATIONS,
        escape::EXIT_ALTERNATE_SCREEN,
        escape::pop_window_title()
    )?;
    terminal.flush()?;
    Ok(())
}

/// Time to wait for a kitty keyboard protocol query answer before treating the
/// terminal as not speaking the protocol.
pub(super) const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Decide how modified keys reach the TUI.
///
/// `init_terminal` pushes kitty keyboard protocol flags, which real
/// kitty-protocol terminals honor: they answer the `CSI ? u` query below and
/// send modified keys as CSI-u sequences (e.g. Shift+Enter as `\x1b[13;2u`),
/// which termina parses into modifier-carrying key events.
///
/// tmux does not implement the kitty protocol toward panes: it silently
/// ignores both the flag push and the query, and without help it strips the
/// modifiers from keys that have no legacy encoding — Shift+Enter arrives as
/// plain `\r`, indistinguishable from Enter. A silent terminal therefore gets
/// an xterm `modifyOtherKeys` request (`CSI > 4 ; Pv m`); tmux tracks it and
/// starts forwarding modified keys as CSI-u when its `extended-keys` server
/// option is on and `extended-keys-format` is `csi-u` (tmux 3.5+; both default
/// to `off`/`xterm`). The level comes from `modify_other_keys_request`: level 2
/// when the modified keys will arrive as CSI-u, so chords like Ctrl+M stop
/// colliding with their legacy control bytes without Ctrl+C losing its `\x03`.
///
/// Returns `true` when the kitty protocol is available and `false` when the
/// modifyOtherKeys fallback was requested, so `deinit_terminal` can reset it.
pub(super) fn probe_keyboard_protocol(
    term: &mut PlatformTerminal,
    reader: &EventReader,
) -> io::Result<bool> {
    write!(term, "{}", escape::QUERY_KITTY_FLAGS)?;
    term.flush()?;
    if let Ok(true) = reader.poll(Some(PROBE_TIMEOUT), kitty_flags_report) {
        // Consume the report so it never surfaces as a stray CSI event;
        // keystrokes typed during the wait stay buffered for the stream.
        let _ = reader.read(kitty_flags_report)?;
        return Ok(true);
    }
    write!(term, "{}", modify_other_keys_request(tmux_forwards_csi_u()))?;
    term.flush()?;
    Ok(false)
}

/// The `modifyOtherKeys` level to request from a terminal that stayed silent
/// during the kitty probe.
///
/// Level 2 is worth asking for only where modified keys come back as CSI-u:
/// tmux with `extended-keys on` and `extended-keys-format csi-u` then forwards
/// every modified chord that way, so Ctrl+M arrives as `CSI 109;5u` rather than
/// the CR that Enter also sends — level 1 deliberately leaves chords with a
/// legacy control byte alone, which is why the Ctrl+M command-menu binding
/// stayed dead under tmux. `tmux_forwards_csi_u` is what establishes that.
///
/// Everywhere else level 1 stands: extended keys arrive in the xterm
/// `CSI 27 ; mod ; code ~` form that termina's parser drops, so level 2 would
/// turn working legacy chords (Ctrl+C, Ctrl+J, ...) into sequences nothing can
/// decode — a quit binding that stops quitting, to fix one binding that still
/// works as Enter.
pub(super) fn modify_other_keys_request(csi_u_extended_keys: bool) -> Csi {
    if csi_u_extended_keys {
        escape::REQUEST_MODIFY_OTHER_KEYS_LEVEL2
    } else {
        escape::REQUEST_MODIFY_OTHER_KEYS_LEVEL1
    }
}

/// Whether tmux will encode the extended keys we are about to ask for as CSI-u
/// — the one encoding termina's parser understands.
///
/// tmux's `extended-keys-format` is a *server* option a pane cannot change: the
/// format is the user's choice, and it defaults to `xterm` (alongside
/// `extended-keys off`). Only `csi-u` output is worth asking level 2 for. At
/// `xterm` the extended keys arrive as `CSI 27 ; mod ; code ~`, which termina
/// drops, so level 2 would turn Ctrl+C into an undecodable sequence where level
/// 1 leaves its `\x03` alone — a quit binding that stops quitting, to fix one
/// binding that still reaches Enter.
///
/// `extended-keys` itself is deliberately not consulted: with it `off` tmux
/// ignores the level request entirely (measured: keys byte-identical to no
/// request), and with it `on` or `always` the format above decides how keys
/// arrive. Requiring it to be on would only strand users who enable extended
/// keys mid-session.
///
/// An option tmux does not know reads as `None` — versions predating
/// `extended-keys-format` (tmux 3.5) fold modifyOtherKeys levels 1 and 2 into
/// one extended mode, so the lower level is equivalent there rather than worse.
pub(super) fn tmux_forwards_csi_u() -> bool {
    in_tmux() && tmux_format_is_csi_u(tmux_option("extended-keys-format").as_deref())
}

/// Whether tmux's `extended-keys-format` says modified keys come back as CSI-u.
pub(super) fn tmux_format_is_csi_u(format: Option<&str>) -> bool {
    format == Some("csi-u")
}

/// Read one tmux server option (`tmux show-options -sv <name>`), without the
/// trailing newline. `None` when tmux cannot be run or does not know the
/// option. The child inherits `TMUX`, so it addresses the server this pane
/// belongs to.
pub(super) fn tmux_option(name: &str) -> Option<String> {
    let out = std::process::Command::new("tmux")
        .args(["show-options", "-sv", name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let value = String::from_utf8(out.stdout).ok()?;
    Some(value.trim().to_owned())
}

/// Whether the TUI runs inside a tmux pane (`$TMUX` is set).
pub(super) fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}

/// Matches the kitty keyboard flags report (`CSI ? flags u`). Non-matching
/// events are retained by the reader for later consumers.
pub(super) fn kitty_flags_report(event: &TerminalEvent) -> bool {
    matches!(
        event,
        TerminalEvent::Csi(Csi::Keyboard(Keyboard::ReportFlags(_)))
    )
}

/// Ask the terminal for its cell size in pixels (`CSI 16 t`) and return the
/// report — the image renderers' font metrics. `None` when the terminal
/// stays silent (or reports unusable values): rendering then keeps the
/// 8×16 fallback. Answered by the kitty-graphics-family terminals, exactly
/// the ones the auto-detected protocols select.
pub(super) fn probe_cell_size(
    term: &mut PlatformTerminal,
    reader: &EventReader,
) -> io::Result<Option<(u16, u16)>> {
    write!(term, "{}", escape::QUERY_CELL_SIZE_PX)?;
    term.flush()?;
    if let Ok(true) = reader.poll(Some(PROBE_TIMEOUT), cell_size_report) {
        // Consume the report so it never surfaces as a stray CSI event.
        return Ok(match reader.read(cell_size_report)? {
            TerminalEvent::Csi(Csi::Window(window)) => match window.as_ref() {
                Window::ReportCellSizePixelsResponse {
                    width: Some(width),
                    height: Some(height),
                } if *width > 0
                    && *height > 0
                    && *width <= u16::MAX as i64
                    && *height <= u16::MAX as i64 =>
                {
                    Some((*width as u16, *height as u16))
                }
                _ => None,
            },
            _ => None,
        });
    }
    Ok(None)
}

/// Matches the cell-size report (`CSI 6 ; height ; width t`). Non-matching
/// events are retained by the reader for later consumers.
pub(super) fn cell_size_report(event: &TerminalEvent) -> bool {
    matches!(
        event,
        TerminalEvent::Csi(Csi::Window(window))
            if matches!(
                **window,
                Window::ReportCellSizePixelsResponse { .. }
            )
    )
}
