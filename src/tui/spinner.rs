use std::sync::OnceLock;
use std::time::Duration;

use frameplay::{FrameTimeReference, Frameplay, FrameplayOptions};
use ratatui::prelude::*;

use super::theme;

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const GENERATING_FRAMES: [&str; 18] = [
    "  ⢀⣾⣿⡿⠁  ",
    "  ⠐⣻⣿⣯⠄  ",
    "  ⠚⢛⣿⣥⡤  ",
    " ⠐⠛⠛⣫⣤⣤⠄ ",
    " ⠚⠛⠛⢁⣤⣤⡤ ",
    "⠐⠛⠛⠋ ⣠⣤⣤⠄",
    "⠚⠛⠛⠁ ⢀⣤⣤⡤",
    "⠻⠛⠋   ⣠⣤⣦",
    "⢿⠛⠁   ⢀⣤⣷",
    "⣿⠏     ⣰⣿",
    "⣿⡥     ⢚⣿",
    "⣷⣤⠄   ⠐⠛⢿",
    "⣦⣤⡤   ⠚⠛⠻",
    "⣠⣤⣤⠄ ⠐⠛⠛⠋",
    "⢀⣤⣤⡤ ⠚⠛⠛⠁",
    " ⣠⣤⣤⠔⠛⠛⠋ ",
    " ⢀⣤⣤⡾⠛⠛⠁ ",
    "  ⣠⣴⣿⠟⠋  ",
];

const WAIT_FRAMES: [&str; 2] = ["⣿⣿⣿⣿⣿⣿⣿⣿⣿", "         "];

/// The diamond spinner a running subagent block shows: the diamond fills in
/// (`◇ ◈ ◆`) and empties again, one cell wide so the header never shifts.
const DIAMOND_FRAMES: [&str; 4] = ["◇", "◈", "◆", "◈"];

const INITIALIZING_FRAMES: [&str; 16] = [
    " ⣿⣿⣿⣿    ",
    " ⢸⣿⣿⣿⡇   ",
    "  ⣿⣿⣿⣿   ",
    "  ⢸⣿⣿⣿⡇  ",
    "   ⣿⣿⣿⣿  ",
    "   ⢸⣿⣿⣿⡇ ",
    "    ⣿⣿⣿⣿ ",
    "⡇   ⢸⣿⣿⣿⡇",
    "⣿    ⣿⣿⣿⣿",
    "⣿⡇   ⢸⣿⣿⣿",
    "⣿⣿    ⣿⣿⣿",
    "⣿⣿⡇   ⢸⣿⣿",
    "⣿⣿⣿    ⣿⣿",
    "⣿⣿⣿⡇   ⢸⣿",
    "⣿⣿⣿⣿    ⣿",
    "⢸⣿⣿⣿⡇   ⢸",
];

const TOOL_FRAMES: [&str; 28] = [
    "         ",
    "⡀       ⢀",
    "⣄       ⣠",
    "⣦⡀     ⢀⣴",
    "⣷⣄     ⣠⣾",
    "⣿⣦⡀   ⢀⣴⣿",
    "⣿⣷⣄   ⣠⣾⣿",
    "⣿⣿⣦⡀ ⢀⣴⣿⣿",
    "⢿⣿⣷⣄ ⣠⣾⣿⡿",
    "⠻⣿⣿⣦⣀⣴⣿⣿⠟",
    "⠙⢿⣿⣷⣤⣾⣿⡿⠋",
    "⠈⠻⣿⣿⣶⣿⣿⠟⠁",
    " ⠙⢿⣿⣿⣿⡿⠋ ",
    "  ⢻⣿⣿⣿⡟  ",
    "  ⢸⣿⣿⣿⡇  ",
    "  ⣼⣿⣿⣿⣧  ",
    " ⣠⣾⣿⣿⣿⣷⣄ ",
    "⢀⣴⣿⣿⠿⣿⣿⣦⡀",
    "⣠⣾⣿⡿⠛⢿⣿⣷⣄",
    "⣴⣿⣿⠟⠉⠻⣿⣿⣦",
    "⣾⣿⡿⠋ ⠙⢿⣿⣷",
    "⣿⣿⠟⠁ ⠈⠻⣿⣿",
    "⣿⡿⠋   ⠙⢿⣿",
    "⣿⠟⠁   ⠈⠻⣿",
    "⡿⠋     ⠙⢿",
    "⠟⠁     ⠈⠻",
    "⠋       ⠙",
    "⠁       ⠈",
];

/// Which spinner a render-loop wake is scheduled for. Each kind animates at
/// its own frame rate, so the loop wakes at the earliest next frame change
/// across the kinds currently visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpinnerKind {
    /// The narrow inline spinner (block headers, sidebar, overlays).
    Inline,
    /// The wide status-row spinner shown while a sent turn waits for the
    /// model's first output — nothing has streamed back yet.
    Initializing,
    /// The wide status-row spinner shown while the model is generating.
    Generating,
    /// The wide status-row spinner shown while a tool is running.
    Tool,
    /// The wide status-row spinner shown while a tool is blocked waiting on
    /// the user (e.g. an open `question` prompt).
    Waiting,
    /// The diamond spinner a running subagent block shows.
    Subagent,
}

fn spinner_options(frame_rate: u32) -> FrameplayOptions {
    FrameplayOptions {
        frame_time_reference: FrameTimeReference::StartTime,
        frame_rate,
    }
}

fn frameplay(kind: SpinnerKind) -> &'static Frameplay<&'static str> {
    static INLINE: OnceLock<Frameplay<&'static str>> = OnceLock::new();
    static INITIALIZING: OnceLock<Frameplay<&'static str>> = OnceLock::new();
    static GENERATING: OnceLock<Frameplay<&'static str>> = OnceLock::new();
    static TOOL: OnceLock<Frameplay<&'static str>> = OnceLock::new();
    static WAITING: OnceLock<Frameplay<&'static str>> = OnceLock::new();
    static SUBAGENT: OnceLock<Frameplay<&'static str>> = OnceLock::new();

    match kind {
        SpinnerKind::Inline => INLINE.get_or_init(|| Frameplay::new(FRAMES, spinner_options(14))),
        SpinnerKind::Initializing => {
            INITIALIZING.get_or_init(|| Frameplay::new(INITIALIZING_FRAMES, spinner_options(14)))
        }
        SpinnerKind::Generating => {
            GENERATING.get_or_init(|| Frameplay::new(GENERATING_FRAMES, spinner_options(14)))
        }
        SpinnerKind::Tool => TOOL.get_or_init(|| Frameplay::new(TOOL_FRAMES, spinner_options(14))),
        SpinnerKind::Waiting => {
            WAITING.get_or_init(|| Frameplay::new(WAIT_FRAMES, spinner_options(1)))
        }
        SpinnerKind::Subagent => {
            SUBAGENT.get_or_init(|| Frameplay::new(DIAMOND_FRAMES, spinner_options(6)))
        }
    }
}

/// Earliest duration until the next frame change across the active `kinds`.
/// `None` when no spinner is animating.
pub fn next_wake(kinds: impl IntoIterator<Item = SpinnerKind>) -> Option<Duration> {
    kinds
        .into_iter()
        .filter_map(|kind| frameplay(kind).time_to_next_frame())
        .min()
}

/// The current inline spinner frame, advanced by wall-clock time so all
/// spinners stay in sync without mutable state.
pub fn spinner_frame() -> &'static str {
    frameplay(SpinnerKind::Inline).get_frame()
}

/// A styled spinner span in the accent color.
pub fn spinner() -> Span<'static> {
    Span::raw(spinner_frame()).fg(theme::accent())
}

/// The header glyph of a tool call queued behind its batch's tool-concurrency
/// limit: a hollow diamond, held still (nothing of the call has started, so
/// there is no rotation to animate) and dimmed to read as *not yet* next to a
/// running block's spinner.
pub fn queued() -> Span<'static> {
    Span::raw(QUEUED).fg(theme::text_muted())
}

/// The waiting glyph itself, one cell wide like [`FRAMES`].
const QUEUED: &str = "◇";

/// The wide status-row spinner shown while a turn was sent but the model has
/// not produced its first output yet.
pub fn initializing_spinner() -> Span<'static> {
    Span::raw(*frameplay(SpinnerKind::Initializing).get_frame()).fg(theme::accent())
}

/// The wide status-row spinner shown while the model is generating.
pub fn generating_spinner() -> Span<'static> {
    Span::raw(*frameplay(SpinnerKind::Generating).get_frame()).fg(theme::accent())
}

/// The wide status-row spinner shown while a tool is running.
pub fn tool_spinner() -> Span<'static> {
    Span::raw(*frameplay(SpinnerKind::Tool).get_frame()).fg(theme::accent())
}

/// The wide status-row spinner shown while a tool is blocked waiting on the
/// user (e.g. an open `question` prompt).
pub fn wait_spinner() -> Span<'static> {
    Span::raw(*frameplay(SpinnerKind::Waiting).get_frame()).fg(theme::accent())
}

/// The diamond spinner a running subagent block shows (`◇ ◈ ◆ ◈`).
pub fn subagent_spinner() -> Span<'static> {
    Span::raw(*frameplay(SpinnerKind::Subagent).get_frame()).fg(theme::accent())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every wide status-row spinner pads its frames to one fixed width: a
    /// short or long frame would shove the status text sideways on each tick.
    #[test]
    fn wide_status_row_frames_keep_a_fixed_width() {
        for (name, frames) in [
            ("initializing", &INITIALIZING_FRAMES[..]),
            ("generating", &GENERATING_FRAMES[..]),
            ("tool", &TOOL_FRAMES[..]),
            ("waiting", &WAIT_FRAMES[..]),
        ] {
            let width = frames[0].chars().count();
            for frame in frames {
                assert_eq!(
                    frame.chars().count(),
                    width,
                    "{name} frame {frame:?} breaks the {width}-cell width"
                );
            }
        }
    }

    /// The narrow inline spinner is one cell wide.
    #[test]
    fn inline_frames_are_one_cell_wide() {
        for frame in FRAMES {
            assert_eq!(frame.chars().count(), 1, "inline frame {frame:?}");
        }
        // The queued glyph shares the inline spinner's cell, so a block header
        // does not shift when its call starts running.
        assert_eq!(QUEUED.chars().count(), 1, "queued glyph {QUEUED:?}");
    }

    /// The subagent's diamond spinner cycles through all three diamond states
    /// and stays one cell wide, so a subagent header never shifts.
    #[test]
    fn diamond_frames_cycle_and_stay_one_cell_wide() {
        for frame in DIAMOND_FRAMES {
            assert_eq!(frame.chars().count(), 1, "diamond frame {frame:?}");
        }
        assert_eq!(DIAMOND_FRAMES[0], "◇", "hollow");
        assert_eq!(DIAMOND_FRAMES[1], "◈", "half");
        assert_eq!(DIAMOND_FRAMES[2], "◆", "solid");
        assert_eq!(DIAMOND_FRAMES[3], "◈", "half again: it pulses");
    }
}
