use ratatui::{
    Frame,
    layout::Rect,
    prelude::*,
    text::{Line, Span},
};

use crate::tui::theme;

pub struct VersionBar {
    alignment: HorizontalAlignment,
    /// Why this client and the running daemon disagree, when they do.
    line: Line<'static>,
    warning: Option<String>,
}

impl VersionBar {
    pub fn new(alignment: HorizontalAlignment) -> Self {
        Self {
            alignment,
            warning: None,
            line: Self::build_line(alignment),
        }
    }

    /// Shows (or clears) the "this client and the server disagree" marker.
    ///
    /// The marker lives on the version line because it *is* a version fact, and because the
    /// status row is where a user looks to ask "what am I running". The full explanation goes
    /// to the popup at startup; this is the reminder that keeps being true afterwards.
    pub fn set_warning(&mut self, warning: Option<String>) {
        self.warning = warning;
        self.line = Self::build_line_with(self.alignment, self.warning.as_deref());
    }

    /// Re-bakes the cached line after the theme palette changed (theme picker
    /// preview/apply/restore or a config reload); the line's colors are
    /// captured from [`theme`] at build time.
    pub fn theme_changed(&mut self) {
        self.line = Self::build_line_with(self.alignment, self.warning.as_deref());
    }

    fn build_line(alignment: HorizontalAlignment) -> Line<'static> {
        Self::build_line_with(alignment, None)
    }

    fn build_line_with(alignment: HorizontalAlignment, warning: Option<&str>) -> Line<'static> {
        let mut spans = vec![
            Span::raw("⚔️ Shuvarie ").fg(theme::accent()).bold(),
            Span::raw(version_label()).fg(theme::text_dim()),
        ];
        if let Some(warning) = warning {
            spans.push(Span::raw("  ⚠ ").fg(theme::warning()));
            spans.push(Span::raw(warning.to_string()).fg(theme::warning()));
        }
        Line::from(spans).alignment(alignment)
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect) {
        frame.render_widget(&self.line, area);
    }
}

/// The version the app displays: the crate version, or — on a build stamped with
/// a commit — the short hash in its place, so a debug build is never taken for a
/// release. Shared by the session's version bar and the welcome screen's corner
/// stamp, which must never disagree about what is running.
pub fn version_label() -> String {
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    match option_env!("GIT_COMMIT_SHORT_HASH") {
        Some(hash) => format!("vdebug-{hash}"),
        None => format!("v{VERSION}"),
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;
    use shuvarie_core::ThemeColors;

    use super::*;

    fn fgs(bar: &VersionBar) -> Vec<Option<Color>> {
        bar.line.spans.iter().map(|s| s.style.fg).collect()
    }

    #[test]
    fn theme_changed_rebakes_the_line_with_the_new_palette() {
        struct Restore(ThemeColors);
        impl Drop for Restore {
            fn drop(&mut self) {
                theme::set(self.0);
            }
        }
        let _lock = theme::lock_for_tests();
        let _restore = Restore(theme::current());

        let mut bar = VersionBar::new(HorizontalAlignment::Left);
        let palette = theme::current();
        let before = fgs(&bar);
        assert_eq!(
            before,
            vec![
                Some(Color::Rgb(
                    palette.accent.0,
                    palette.accent.1,
                    palette.accent.2
                )),
                Some(Color::Rgb(
                    palette.text_dim.0,
                    palette.text_dim.1,
                    palette.text_dim.2
                )),
            ],
            "the baked line starts on the current palette"
        );

        let storm = ThemeColors::tokyo_night_storm();
        assert_ne!(
            theme::current(),
            storm,
            "the test depends on distinct palettes"
        );
        theme::set(storm);
        bar.theme_changed();
        assert_eq!(
            fgs(&bar),
            vec![
                Some(Color::Rgb(storm.accent.0, storm.accent.1, storm.accent.2)),
                Some(Color::Rgb(
                    storm.text_dim.0,
                    storm.text_dim.1,
                    storm.text_dim.2
                )),
            ],
            "the baked line repaints with the new palette"
        );
        assert_eq!(bar.line.alignment, Some(Alignment::Left), "alignment kept");
    }
}
