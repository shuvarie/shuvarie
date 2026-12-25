use ratatui::layout::{Alignment, Rect};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Padding, Paragraph};
use shuvarie_core::{
    DiagnosticCounts, KeyAction, LspStatus, McpStatus, McpStatusState, ServerStatus, SidebarPref,
    Skill, SkillWarning, peaks::PeakSchedule,
};
use shuvarie_llm::TokenUsage;
use termina::event::KeyEvent;

use crate::tui::components::VersionBar;
use crate::tui::sidebar::context::ContextDisplay;
use crate::tui::utils::{KeyMap, text::truncate_spans};
use crate::tui::workspace::WorkspaceInfo;

use super::theme;

mod context;

/// Viewport width below which the sidebar auto-collapses when the pref is
/// `auto`. At 80+ columns today's layout is unchanged.
pub const COLLAPSE_BELOW_COLS: u16 = 80;

/// Inner columns of the fixed sidebar body (30-col column minus the 2+2
/// block padding), the budget the workspace path line is formatted against.
const PATH_LINE_COLS: usize = 26;

pub struct Sidebar {
    pub version_bar: VersionBar,
    workspace: WorkspaceInfo,
    scene: Option<String>,
    context: ContextDisplay,
    pub lsp_servers: Vec<LspStatus>,
    pub lsp_enabled: bool,
    pub mcp_servers: Vec<McpStatus>,
    pub skills: Vec<Skill>,
    pub skill_warnings: Vec<SkillWarning>,
    pub todos_done: usize,
    pub todos_total: usize,
    /// The conversation's goals (`/goal`), oldest first; at most one is
    /// active. The Goals section lists them with their status.
    pub goals: Vec<shuvarie_core::Goal>,
    /// Default expansion from `[ui] sidebar`.
    pref: SidebarPref,
    /// Manual Ctrl+W override; wins over `pref` until the config changes it.
    manual: Option<bool>,
    /// Last known viewport width, so a toggle can flip the effective state.
    width: u16,
    lines_cache: Vec<Line<'static>>,
    /// The animated spinner span, captured in `update` and refreshed by the
    /// render loop's spinner wake (`SpinnerUpdate`) so `view` renders cached
    /// state only.
    spinner_span: Span<'static>,
}

pub enum SidebarMessage {
    UpdateConfig {
        context_length: Option<u64>,
        /// The peak/off-peak schedule governing the active model, when the
        /// catalog declares one (`None` hides the countdown).
        peaks: Option<PeakSchedule>,
    },
    UpdateUsage {
        usage: TokenUsage,
        cost: f64,
        /// The request's context footprint (main stream or subagent); `None`
        /// (a zero footprint, or one the provider did not report) leaves the
        /// sidebar's anchor untouched.
        context_tokens: Option<u64>,
    },
    SetUsage {
        usage: TokenUsage,
        cost: f64,
    },
    /// Seeds (or clears, when `None`) the latest main-request context block:
    /// the occupancy anchor the window percentage is taken against, plus the
    /// read tokens and cache-hit percentage. Restored from the loaded
    /// session's persisted request usage; also used to drop stale metrics.
    SetContextRequest {
        usage: Option<TokenUsage>,
    },
    UpdateLsp {
        servers: Vec<LspStatus>,
    },
    UpdateMcp {
        servers: Vec<McpStatus>,
    },
    UpdateSkills {
        skills: Vec<Skill>,
        warnings: Vec<SkillWarning>,
    },
    SetTodos {
        done: usize,
        total: usize,
    },
    /// Replaces the conversation's goals (`/goal`).
    SetGoals {
        goals: Vec<shuvarie_core::Goal>,
    },
    /// Installs the startup workspace (cwd + git branch) shown above the
    /// Context section and on the collapsed footer line.
    SetWorkspace {
        workspace: WorkspaceInfo,
    },
    /// The watched `.git/HEAD` file changed (a checkout or branch switch
    /// made elsewhere, e.g. in another terminal): re-reads the git branch at
    /// the stored workspace path.
    BranchChanged,
    /// The session's current scene (`None` = the built-in Default scene,
    /// which hides the scene line).
    SetScene {
        name: Option<String>,
    },
    /// Applies the `[ui] sidebar` pref and clears any manual override.
    SetPref {
        pref: SidebarPref,
    },
    /// Tracks the viewport width so a toggle can flip the effective state.
    SetWidth {
        cols: u16,
    },
    /// Manual collapse/expand override (Ctrl+W): flips the current effective
    /// state and sticks until `SetPref` arrives again.
    Toggle,
    /// The render loop's spinner wake: recapture the animated spinner span.
    SpinnerUpdate,
    /// The render loop's countdown wake: recompute the active peak phase and
    /// the time left in it.
    PeakTick,
    /// The theme palette changed (theme picker preview/apply/restore or a
    /// config reload): the cached body lines carry resolved theme colors, so
    /// they must be rebuilt; handled by the trailing cache rebuild below.
    ThemeChanged,
}

impl Sidebar {
    pub fn new() -> Self {
        Self {
            version_bar: VersionBar::new(HorizontalAlignment::Left),
            workspace: WorkspaceInfo::default(),
            scene: None,
            context: ContextDisplay::new(),
            lsp_servers: Vec::new(),
            lsp_enabled: true,
            mcp_servers: Vec::new(),
            skills: Vec::new(),
            skill_warnings: Vec::new(),
            todos_done: 0,
            todos_total: 0,
            goals: Vec::new(),
            pref: SidebarPref::Auto,
            manual: None,
            width: 0,
            lines_cache: Vec::new(),
            spinner_span: super::spinner::spinner(),
        }
    }

    pub fn update(&mut self, msg: SidebarMessage) {
        match msg {
            SidebarMessage::UpdateConfig {
                context_length,
                peaks,
            } => {
                self.context.set_context_length(context_length);
                self.context.set_peaks(peaks);
            }
            SidebarMessage::UpdateUsage {
                usage,
                cost,
                context_tokens,
            } => {
                self.context.add_usage(&usage, cost, context_tokens);
            }
            SidebarMessage::SetUsage { usage, cost } => {
                self.context.set_usage(&usage, cost);
            }
            SidebarMessage::SetContextRequest { usage } => {
                self.context.set_request(usage.as_ref());
            }
            SidebarMessage::UpdateLsp { servers } => {
                self.lsp_servers = servers;
            }
            SidebarMessage::UpdateMcp { servers } => {
                self.mcp_servers = servers;
            }
            SidebarMessage::UpdateSkills { skills, warnings } => {
                // Built-in skills ship inside the binary: no directory to open
                // and nothing the user can edit, so the section lists only the
                // on-disk skills.
                self.skills = skills
                    .into_iter()
                    .filter(|skill| skill.builtin.is_none())
                    .collect();
                self.skill_warnings = warnings;
            }
            SidebarMessage::SetTodos { done, total } => {
                self.todos_done = done;
                self.todos_total = total;
            }
            SidebarMessage::SetGoals { goals } => {
                self.goals = goals;
            }
            SidebarMessage::SetWorkspace { workspace } => {
                self.workspace = workspace;
            }
            SidebarMessage::BranchChanged => {
                self.workspace.refresh_branch();
            }
            SidebarMessage::SetScene { name } => {
                self.scene = name;
            }
            SidebarMessage::SetPref { pref } => {
                self.pref = pref;
                self.manual = None;
            }
            SidebarMessage::SetWidth { cols } => {
                self.width = cols;
            }
            SidebarMessage::Toggle => {
                self.manual = Some(!self.collapsed_at(self.width));
            }
            SidebarMessage::SpinnerUpdate => {
                self.spinner_span = super::spinner::spinner();
            }
            SidebarMessage::PeakTick => {
                self.context.refresh_peak();
            }
            SidebarMessage::ThemeChanged => {
                // Re-bake the stateful pieces (the version bar's captured
                // line and the spinner span's accent); the trailing rebuild
                // below re-renders the body lines with the current palette.
                self.version_bar.theme_changed();
                self.spinner_span = super::spinner::spinner();
            }
        }

        self.lines_cache = self.build_lines();
    }

    /// Whether the sidebar renders collapsed at the given viewport width: the
    /// manual override wins, then the config pref, then the width rule.
    pub fn collapsed_at(&self, width: u16) -> bool {
        self.manual.unwrap_or(match self.pref {
            SidebarPref::Auto => width < COLLAPSE_BELOW_COLS,
            SidebarPref::Expanded => false,
            SidebarPref::Collapsed => true,
        })
    }

    /// The workspace directory this tab's core runs in (empty until
    /// `SetWorkspace` lands): what the unstaged-files guard asks `git` about.
    pub fn workspace_path(&self) -> &std::path::Path {
        &self.workspace.path
    }

    /// The git branch of the agent's workspace, when it has one.
    pub fn workspace_branch(&self) -> Option<&str> {
        self.workspace.branch.as_deref()
    }

    /// Whether a peak/off-peak schedule governs the active model: the render
    /// loop wakes for the countdown only while one does.
    pub fn has_peak_schedule(&self) -> bool {
        self.context.has_peak_schedule()
    }

    pub fn map_event(&self, keys: &KeyMap, key: &KeyEvent) -> Option<SidebarMessage> {
        if keys.matches(KeyAction::SidebarToggle, key)
            && key.kind == termina::event::KeyEventKind::Press
        {
            return Some(SidebarMessage::Toggle);
        }
        None
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect) {
        let block = Block::new()
            .bg(theme::surface())
            .padding(Padding::new(2, 2, 1, 1));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [version_area, lines_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)])
                .spacing(1)
                .areas(inner);

        self.version_bar.view(frame, version_area);

        let lines = self.lines_cache.as_slice();
        let para = Paragraph::new(lines).alignment(Alignment::Left);
        frame.render_widget(para, lines_area);
    }

    #[cfg(test)]
    pub(crate) fn rendered_lines(&self) -> &[Line<'static>] {
        &self.lines_cache
    }

    /// The one-line stand-in for the collapsed sidebar, shown between the
    /// status row and the key hint: context info (token totals, window
    /// fraction, read tokens, cache hit, cost, peak countdown) and LSP server
    /// states — no skills, no todos. Truncated to `max_width` display columns.
    pub fn collapsed_line(&self, max_width: usize) -> Line<'static> {
        let mut spans = self.context.compact_spans();
        if self.lsp_enabled && !self.lsp_servers.is_empty() {
            spans.push(Span::raw("  │  ").fg(theme::text_muted()));
            for (i, s) in self.lsp_servers.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::raw("  ").fg(theme::text_muted()));
                }
                match server_marker(s.status) {
                    Some((marker, color)) => spans.push(Span::raw(marker.to_string()).fg(color)),
                    None => spans.push(self.spinner_span.clone()),
                }
                spans.push(Span::raw(" ").fg(theme::text_muted()));
                spans.push(Span::raw(s.name.clone()).fg(theme::text()));
                spans.extend(diagnostic_count_spans(s.diagnostics));
            }
        }
        if !self.mcp_servers.is_empty() {
            spans.push(Span::raw("  │  ").fg(theme::text_muted()));
            for (i, s) in self.mcp_servers.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::raw("  ").fg(theme::text_muted()));
                }
                spans.push(mcp_marker_span(s.state));
                spans.push(Span::raw(" ").fg(theme::text_muted()));
                spans.push(Span::raw(s.name.clone()).fg(theme::text()));
            }
        }
        Line::from(truncate_spans(spans, max_width))
    }

    /// Path and branch on one line for the collapsed mode's footer, in the
    /// style of [`WorkspaceInfo::compact_spans`], truncated to `max_width`.
    pub fn workspace_line(&self, max_width: usize) -> Line<'static> {
        let mut spans = self.workspace.compact_spans(max_width);
        if let Some(scene) = &self.scene {
            spans.push(Span::raw("  ⌗ ").fg(theme::text_muted()));
            spans.push(Span::raw(scene.clone()).fg(theme::text()));
        }
        Line::from(truncate_spans(spans, max_width))
    }

    fn build_lines(&self) -> Vec<Line<'static>> {
        let mut lines: Vec<Line> = Vec::new();

        let workspace_lines = self.workspace.section_lines(PATH_LINE_COLS);
        if !workspace_lines.is_empty() {
            lines.extend(workspace_lines);
            lines.push(Line::from(""));
        }

        if let Some(scene) = &self.scene {
            lines.push(Line::from(vec![
                Span::raw("⌗ ").fg(theme::text_muted()),
                Span::raw(scene.clone()).fg(theme::text()),
            ]));
            lines.push(Line::from(""));
        }

        self.context.view(&mut lines);

        if self.todos_total > 0 {
            lines.push(Line::from("Todos").fg(theme::accent()).bold());
            let done_color = if self.todos_done == self.todos_total {
                theme::success()
            } else {
                theme::text()
            };
            lines.push(Line::from(vec![
                Span::raw("  ").fg(theme::text_muted()),
                Span::raw(format!("{}", self.todos_done))
                    .fg(done_color)
                    .bold(),
                Span::raw(format!("/{} done", self.todos_total)).fg(theme::text_dim()),
            ]));
            lines.push(Line::from(""));
        }

        if !self.goals.is_empty() {
            lines.push(Line::from("Goals").fg(theme::accent()).bold());
            for goal in &self.goals {
                let (marker, marker_color) = match goal.status {
                    shuvarie_core::GoalStatus::Active => ("●", theme::accent()),
                    shuvarie_core::GoalStatus::Completed => ("✓", theme::success()),
                    shuvarie_core::GoalStatus::Cancelled => ("×", theme::text_muted()),
                };
                let status_color = match goal.status {
                    shuvarie_core::GoalStatus::Active => theme::text(),
                    shuvarie_core::GoalStatus::Completed => theme::success(),
                    shuvarie_core::GoalStatus::Cancelled => theme::text_dim(),
                };
                let mut row = vec![
                    Span::raw("  ").fg(theme::text_muted()),
                    Span::raw(marker.to_string()).fg(marker_color),
                    Span::raw(format!(" #{} ", goal.id)).fg(theme::text_muted()),
                    Span::raw(goal.status.as_str().to_string()).fg(status_color),
                ];
                if goal.status.is_active() && goal.continuations > 0 {
                    row.push(Span::raw(format!(" ×{}", goal.continuations)).fg(theme::text_dim()));
                }
                lines.push(Line::from(row));
                lines.push(Line::from(format!("    {}", goal.objective)).fg(theme::text_dim()));
                if let Some(summary) = &goal.summary {
                    lines.push(
                        Line::from(format!("    {summary}"))
                            .fg(theme::text_muted())
                            .italic(),
                    );
                }
            }
            lines.push(Line::from(""));
        }

        lines.push(Line::from("LSP").fg(theme::accent()).bold());
        if !self.lsp_enabled {
            lines.push(Line::from("  disabled").fg(theme::text_muted()));
        } else if self.lsp_servers.is_empty() {
            lines.push(Line::from("  no servers").fg(theme::text_muted()));
        } else {
            for s in &self.lsp_servers {
                let mut row = vec![
                    Span::raw("  ").fg(theme::text_muted()),
                    match server_marker(s.status) {
                        Some((marker, color)) => Span::raw(marker.to_string()).fg(color),
                        None => self.spinner_span.clone(),
                    },
                    Span::raw(" ").fg(theme::text_muted()),
                    Span::raw(s.name.clone()).fg(theme::text()),
                ];
                row.extend(diagnostic_count_spans(s.diagnostics));
                lines.push(Line::from(row));
                if let Some(err) = &s.error {
                    lines.push(
                        Line::from(format!("    {err}"))
                            .fg(theme::text_muted())
                            .italic(),
                    );
                }
            }
        }
        lines.push(Line::from(""));

        if !self.mcp_servers.is_empty() {
            lines.push(Line::from("MCP").fg(theme::accent()).bold());
            for s in &self.mcp_servers {
                let mut row = vec![
                    Span::raw("  ").fg(theme::text_muted()),
                    mcp_marker_span(s.state),
                    Span::raw(" ").fg(theme::text_muted()),
                    Span::raw(s.name.clone()).fg(theme::text()),
                    Span::raw(format!(" {}", s.transport)).fg(theme::text_muted()),
                ];
                if s.tools > 0 {
                    row.push(Span::raw(format!("  ⚙{}", s.tools)).fg(theme::text_dim()));
                }
                lines.push(Line::from(row));
                if let Some(err) = &s.error {
                    lines.push(
                        Line::from(format!("    {err}"))
                            .fg(theme::text_muted())
                            .italic(),
                    );
                }
            }
            lines.push(Line::from(""));
        }

        lines.push(Line::from("Skills").fg(theme::accent()).bold());
        if self.skills.is_empty() {
            lines.push(Line::from("  none").fg(theme::text_muted()));
        } else {
            lines.extend(self.skills.iter().map(skill_line));
        }
        for warning in &self.skill_warnings {
            let label = warning
                .path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| warning.path.display().to_string());
            lines.push(
                Line::from(format!("  ! {label}: {}", warning.message))
                    .fg(theme::warning())
                    .italic(),
            );
        }

        lines
    }
}

impl Default for Sidebar {
    fn default() -> Self {
        Self::new()
    }
}

/// One row of the Skills section: the skill name plus its provenance labels.
///
/// A skill hidden from the model preamble is muted, an ordinary skill is bold,
/// and a skill that lives outside the workspace carries a `(global)` label.
/// Built-in skills never reach here: `UpdateSkills` drops them.
fn skill_line(skill: &Skill) -> Line<'static> {
    let name_style = if skill.disable_model_invocation {
        Style::new().fg(theme::text_muted())
    } else {
        Style::new().fg(theme::text()).bold()
    };
    let mut spans = vec![Span::styled(format!("  {}", skill.name), name_style)];
    if skill.global {
        spans.push(Span::styled(
            " (global)",
            Style::new().fg(theme::text_muted()),
        ));
    }
    Line::from(spans)
}

/// Status marker for a settled server; `None` while animating (the spinner
/// span stands in).
fn server_marker(status: ServerStatus) -> Option<(&'static str, Color)> {
    match status {
        ServerStatus::Running => Some(("✓", theme::success())),
        ServerStatus::Starting | ServerStatus::Stopping => None,
        ServerStatus::Stopped => Some(("○", theme::text_muted())),
        ServerStatus::Failed => Some(("✗", theme::error())),
    }
}

/// The severity tally of an LSP server's diagnostics, one span per non-empty
/// severity — `✗2 ⚠5 ℹ1` — each in its own colour, so an error never reads as
/// just another warning. Hints trail in muted ink; a clean server adds nothing.
fn diagnostic_count_spans(counts: DiagnosticCounts) -> Vec<Span<'static>> {
    [
        (counts.errors, "✗", theme::error()),
        (counts.warnings, "⚠", theme::warning()),
        (counts.infos, "ℹ", theme::accent()),
        (counts.hints, "✎", theme::text_dim()),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, glyph, color)| Span::raw(format!(" {glyph}{n}")).fg(color))
    .collect()
}

/// Marker for an MCP server state. Unlike LSP the snapshot has no
/// transitional state, so every state has a fixed marker.
fn mcp_marker_span(state: McpStatusState) -> Span<'static> {
    let (marker, color) = match state {
        McpStatusState::Connected => ("✓", theme::success()),
        McpStatusState::Configured => ("○", theme::text_muted()),
        McpStatusState::Failed | McpStatusState::Crashed => ("✗", theme::error()),
    };
    Span::raw(marker).fg(color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use termina::event::KeyCode;

    fn text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn todos_section_hidden_when_empty() {
        let sidebar = Sidebar::new();
        assert!(!text(sidebar.rendered_lines()).contains("Todos"));
    }

    #[test]
    fn mcp_section_lists_servers_with_state_transport_and_tools() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateMcp {
            servers: vec![McpStatus {
                name: "github".into(),
                transport: "stdio",
                state: McpStatusState::Connected,
                tools: 3,
                error: None,
            }],
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("MCP"), "body: {rendered}");
        assert!(rendered.contains("✓ github stdio"), "body: {rendered}");
        assert!(rendered.contains("⚙3"), "body: {rendered}");
    }

    #[test]
    fn mcp_section_shows_error_line_for_failures() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateMcp {
            servers: vec![McpStatus {
                name: "github".into(),
                transport: "http",
                state: McpStatusState::Failed,
                tools: 0,
                error: Some("spawn failed: no such binary".into()),
            }],
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("✗ github http"), "body: {rendered}");
        assert!(rendered.contains("spawn failed"), "body: {rendered}");
    }

    #[test]
    fn mcp_section_hidden_when_empty() {
        let mut sidebar = Sidebar::new();
        // The lines cache is built on the first update; nudge it with a
        // no-op message so the empty-config rendering is checked.
        sidebar.update(SidebarMessage::SetWidth { cols: 100 });
        let rendered = text(sidebar.rendered_lines());
        assert!(!rendered.contains("MCP"), "body: {rendered}");
    }

    #[test]
    fn lsp_row_splits_diagnostics_by_severity_and_has_no_pid() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateLsp {
            servers: vec![lsp_status(
                "rust-analyzer",
                ServerStatus::Running,
                counts(2, 1, 3, 0),
            )],
        });
        let lines = sidebar.rendered_lines();
        let row = lines
            .iter()
            .find(|l| text(std::slice::from_ref(*l)).contains("rust-analyzer"))
            .expect("an LSP row");
        assert_eq!(
            text(std::slice::from_ref(row)),
            "  ✓ rust-analyzer ✗2 ⚠1 ℹ3"
        );
        let color_of = |glyph: &str| {
            row.spans
                .iter()
                .find(|s| s.content.contains(glyph))
                .expect("a severity mark")
                .style
                .fg
        };
        assert_eq!(color_of("✗"), Some(theme::error()));
        assert_eq!(color_of("⚠"), Some(theme::warning()));
        assert_eq!(color_of("ℹ"), Some(theme::accent()));
    }

    #[test]
    fn lsp_row_of_a_clean_server_carries_no_severity_marks() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateLsp {
            servers: vec![lsp_status(
                "rust-analyzer",
                ServerStatus::Running,
                counts(0, 0, 0, 0),
            )],
        });
        let rendered = text(sidebar.rendered_lines());
        let row = rendered
            .lines()
            .find(|l| l.contains("rust-analyzer"))
            .expect("an LSP row");
        assert_eq!(row, "  ✓ rust-analyzer");
    }

    fn skill(name: &str, builtin: Option<&'static str>, global: bool) -> Skill {
        Skill {
            name: name.into(),
            description: String::new(),
            tags: Vec::new(),
            category: None,
            path: if builtin.is_some() {
                std::path::PathBuf::new()
            } else {
                format!("/skills/{name}").into()
            },
            global,
            disable_model_invocation: false,
            builtin,
        }
    }

    /// The row whose rendered text contains `needle`.
    fn row<'a>(lines: &'a [Line<'static>], needle: &str) -> &'a Line<'static> {
        lines
            .iter()
            .find(|l| {
                let rendered: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
                rendered.contains(needle)
            })
            .unwrap_or_else(|| panic!("no row containing {needle:?}"))
    }

    #[test]
    fn skills_section_hides_builtin_skills() {
        let _lock = theme::lock_for_tests();
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateSkills {
            skills: vec![
                skill("codemode", Some("(built-in body)"), false),
                skill("ratatui", None, false),
                skill("tokio", None, true),
            ],
            warnings: Vec::new(),
        });
        let lines = sidebar.rendered_lines();

        // The built-in skill is not listed at all: no name, no label either.
        let rendered = text(lines);
        assert!(!rendered.contains("codemode"), "body: {rendered}");
        assert!(!rendered.contains("builtin"), "body: {rendered}");

        // An ordinary skill keeps the bright bold name and no label.
        let plain = row(lines, "ratatui");
        assert_eq!(plain.spans.len(), 1, "no label for a plain skill");
        assert_eq!(plain.spans[0].style.fg, Some(theme::text()));
        assert!(plain.spans[0].style.add_modifier.contains(Modifier::BOLD));

        // A global skill keeps its own label.
        let global = row(lines, "tokio");
        assert_eq!(global.spans[1].content.as_ref(), " (global)");
        assert_eq!(global.spans[1].style.fg, Some(theme::text_muted()));
    }

    #[test]
    fn skills_section_reads_none_when_only_builtins_are_loaded() {
        let _lock = theme::lock_for_tests();
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateSkills {
            skills: vec![skill("codemode", Some("(built-in body)"), false)],
            warnings: Vec::new(),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("Skills\n  none"), "body: {rendered}");
    }

    #[test]
    fn collapsed_line_includes_mcp_servers() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateMcp {
            servers: vec![McpStatus {
                name: "deepwiki".into(),
                transport: "http",
                state: McpStatusState::Connected,
                tools: 5,
                error: None,
            }],
        });
        let joined: String = sidebar
            .collapsed_line(200)
            .spans
            .iter()
            .map(|s| s.content.clone())
            .collect();
        assert!(joined.contains("deepwiki"), "{joined}");
    }

    #[test]
    fn todos_section_shows_done_and_total() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetTodos { done: 2, total: 5 });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("Todos"), "body: {rendered}");
        assert!(rendered.contains("2/5 done"), "body: {rendered}");
    }

    #[test]
    fn todos_section_reset_hides_again() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetTodos { done: 3, total: 3 });
        sidebar.update(SidebarMessage::SetTodos { done: 0, total: 0 });
        assert!(!text(sidebar.rendered_lines()).contains("Todos"));
    }

    #[test]
    fn goals_section_lists_each_goal_with_its_status() {
        use shuvarie_core::{Goal, GoalStatus};

        let mut sidebar = Sidebar::new();
        // No goals: the section stays hidden.
        assert!(!text(sidebar.rendered_lines()).contains("Goals"));
        sidebar.update(SidebarMessage::SetGoals {
            goals: vec![
                Goal {
                    id: 1,
                    objective: "Migrate the auth package".into(),
                    status: GoalStatus::Completed,
                    summary: Some("tests green".into()),
                    continuations: 2,
                    started_ms: 0,
                },
                Goal {
                    id: 2,
                    objective: "Sweep the failing tests".into(),
                    status: GoalStatus::Active,
                    summary: None,
                    continuations: 1,
                    started_ms: 0,
                },
            ],
        });
        let lines = sidebar.rendered_lines();
        let rendered = text(lines);
        assert!(rendered.contains("Goals"), "body: {rendered}");
        assert!(
            rendered.contains("#1 Completed"),
            "the completed goal keeps its status: {rendered}"
        );
        assert!(rendered.contains("Migrate the auth package"), "{rendered}");
        assert!(rendered.contains("tests green"), "evidence: {rendered}");
        assert!(
            rendered.contains("#2 Active") && rendered.contains("×1"),
            "the active goal shows its continuations: {rendered}"
        );
        assert!(rendered.contains("Sweep the failing tests"), "{rendered}");
        // The active goal's marker is the accent color.
        let active = lines
            .iter()
            .find(|line| {
                line.spans
                    .iter()
                    .any(|span| span.content.contains("Active"))
            })
            .expect("an active goal row");
        assert_eq!(active.spans[1].style.fg, Some(theme::accent()));
    }

    #[test]
    fn context_section_shows_tokens_and_cost() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(22_400))
                .input_tokens(Some(10_100))
                .output_tokens(Some(12_300)),
            cost: 0.125,
            context_tokens: None,
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("↑10.1k"), "body: {rendered}");
        assert!(rendered.contains("↓12.3k"), "body: {rendered}");
        assert!(rendered.contains("Cost $0.12"), "body: {rendered}");
        assert!(!rendered.contains("Think"), "body: {rendered}");
        assert!(!rendered.contains("Cache"), "body: {rendered}");
        assert!(!rendered.contains('%'), "body: {rendered}");
    }

    #[test]
    fn context_section_shows_think_and_cache_when_present() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(11_756))
                .input_tokens(Some(10_100))
                .output_tokens(Some(1_656))
                .reasoning_tokens(Some(12_000))
                .cached_input_tokens(Some(456)),
            cost: 0.0,
            context_tokens: None,
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("Think 12k"), "body: {rendered}");
        assert!(rendered.contains("Cache 456"), "body: {rendered}");
    }

    #[test]
    fn context_section_shows_window_fraction() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new().output_tokens(Some(12_300)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("↑0 ↓12.3k"), "body: {rendered}");
        assert!(rendered.contains("84k/200k (42%)"), "body: {rendered}");
    }

    #[test]
    fn context_section_shows_read_and_cache_hit() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(20_200))
                .input_tokens(Some(600))
                .output_tokens(Some(200))
                .cached_input_tokens(Some(19_400)),
            cost: 0.0,
            context_tokens: Some(20_200),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("R20k CH97%"), "body: {rendered}");
    }

    #[test]
    fn context_section_read_line_between_window_and_cost() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(20_200))
                .input_tokens(Some(600))
                .output_tokens(Some(200))
                .cached_input_tokens(Some(19_400)),
            cost: 0.5,
            context_tokens: Some(20_200),
        });
        let lines = sidebar.rendered_lines();
        let pos = |needle: &str| {
            lines
                .iter()
                .position(|l| text(std::slice::from_ref(l)).contains(needle))
        };
        let window = pos("20.2k/200k (10%)");
        let read = pos("R20k CH97%");
        let cost = pos("Cost $0.50");
        assert!(window.is_some(), "body: {}", text(lines));
        assert!(read.is_some(), "body: {}", text(lines));
        assert!(cost.is_some(), "body: {}", text(lines));
        assert!(read > window && cost > read, "order: {}", text(lines));
    }

    #[test]
    fn context_section_hides_cache_hit_without_cached_tokens() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(20_200))
                .input_tokens(Some(20_000))
                .output_tokens(Some(200)),
            cost: 0.0,
            context_tokens: Some(20_200),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("R20k"), "body: {rendered}");
        assert!(!rendered.contains("CH"), "body: {rendered}");
    }

    #[test]
    fn context_section_hides_read_and_cache_when_worker_only() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .input_tokens(Some(10_100))
                .output_tokens(Some(200)),
            cost: 0.0,
            context_tokens: None,
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(!rendered.contains("R10.1k"), "body: {rendered}");
        assert!(!rendered.contains("CH"), "body: {rendered}");
    }

    #[test]
    fn context_section_cache_hit_caps_at_100_percent() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(20_200))
                .input_tokens(Some(20_000))
                .output_tokens(Some(200))
                .cached_input_tokens(Some(21_000)),
            cost: 0.0,
            context_tokens: Some(20_200),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("R20k CH100%"), "body: {rendered}");
    }

    #[test]
    fn context_section_window_line_below_token_line() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .input_tokens(Some(10_100))
                .output_tokens(Some(12_300)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });
        let lines = sidebar.rendered_lines();
        let pos = |needle: &str| {
            lines
                .iter()
                .position(|l| text(std::slice::from_ref(l)).contains(needle))
        };
        let tokens = pos("↑10.1k");
        let window = pos("84k/200k (42%)");
        assert!(tokens.is_some(), "body: {}", text(lines));
        assert!(window.is_some(), "body: {}", text(lines));
        assert!(
            window > tokens,
            "window line must come after tokens: {}",
            text(lines)
        );
        let tokens_line = text(std::slice::from_ref(&lines[tokens.unwrap()]));
        assert!(
            !tokens_line.contains('%'),
            "percentage lives on the window line: {tokens_line:?}"
        );
    }

    #[test]
    fn context_section_window_caps_at_100_percent() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(1_048_576),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new().output_tokens(Some(5_000_000)),
            cost: 0.0,
            context_tokens: Some(5_000_000),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("(100%)"), "body: {rendered}");
        assert!(rendered.contains("5M/1M"), "body: {rendered}");
    }

    #[test]
    fn context_section_live_updates_accumulate_then_snapshot_replaces() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .input_tokens(Some(1_000))
                .output_tokens(Some(500)),
            cost: 0.01,
            context_tokens: Some(2_500),
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .input_tokens(Some(2_000))
                .output_tokens(Some(1_000)),
            cost: 0.02,
            context_tokens: None,
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("↑3k ↓1.5k"), "body: {rendered}");
        assert!(rendered.contains("Cost $0.03"), "body: {rendered}");
        sidebar.update(SidebarMessage::SetUsage {
            usage: TokenUsage::new()
                .input_tokens(Some(10))
                .output_tokens(Some(20)),
            cost: 0.5,
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("↑10 ↓20"), "body: {rendered}");
        assert!(rendered.contains("Cost $0.50"), "body: {rendered}");
    }

    #[test]
    fn context_section_set_usage_replaces_totals() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(50_000))
                .input_tokens(Some(50_000)),
            cost: 1.0,
            context_tokens: Some(84_000),
        });
        sidebar.update(SidebarMessage::SetUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(10_000))
                .input_tokens(Some(10_000)),
            cost: 0.2,
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("↑10k"), "body: {rendered}");
        assert!(rendered.contains("$0.20"), "body: {rendered}");
        assert!(!rendered.contains("↑50k"), "body: {rendered}");
        assert!(
            rendered.contains("R50k"),
            "snapshot keeps the latest-request read tokens: {rendered}"
        );
    }

    #[test]
    fn context_section_worker_usage_updates_anchor() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new().total_tokens(Some(84_000)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });
        // A subagent reports its own conversation's footprint and read/cache
        // split: the panel follows the latest request from any agent.
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(20_000))
                .input_tokens(Some(19_000))
                .output_tokens(Some(1_000))
                .cached_input_tokens(Some(9_500)),
            cost: 0.0,
            context_tokens: Some(20_000),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(
            rendered.contains("20k/200k (10%)"),
            "worker usage anchors the occupancy: {rendered}"
        );
        assert!(
            rendered.contains("R19k CH50%"),
            "worker usage updates the request metrics: {rendered}"
        );
    }

    #[test]
    fn context_section_unknown_footprint_keeps_anchor() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new().total_tokens(Some(84_000)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });
        // A request whose provider reported no usable footprint keeps the
        // last known anchor instead of clearing it.
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new().total_tokens(Some(8_000)),
            cost: 0.0,
            context_tokens: None,
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(
            rendered.contains("84k/200k (42%)"),
            "an unknown footprint must not replace the anchor: {rendered}"
        );
        assert!(
            rendered.contains("R84k"),
            "an unknown footprint must not replace the read tokens: {rendered}"
        );
    }

    #[test]
    fn context_section_set_context_request_clears_anchor() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new().total_tokens(Some(84_000)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });
        sidebar.update(SidebarMessage::SetContextRequest { usage: None });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("200k"), "body: {rendered}");
        assert!(!rendered.contains('%'), "body: {rendered}");
        assert!(!rendered.contains("R84k"), "body: {rendered}");
    }

    #[test]
    fn context_section_set_context_request_seeds_anchor_and_cache_metrics() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::SetUsage {
            usage: TokenUsage::default(),
            cost: 0.0,
        });
        sidebar.update(SidebarMessage::SetContextRequest {
            usage: Some(
                TokenUsage::new()
                    .input_tokens(Some(500))
                    .output_tokens(Some(200))
                    .total_tokens(Some(20_200))
                    .cached_input_tokens(Some(19_400)),
            ),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(
            rendered.contains("20.2k/200k (10%)"),
            "restored request seeds the anchor: {rendered}"
        );
        assert!(rendered.contains("R20k"), "body: {rendered}");
        assert!(rendered.contains("CH97%"), "body: {rendered}");

        sidebar.update(SidebarMessage::SetContextRequest { usage: None });
        let rendered = text(sidebar.rendered_lines());
        assert!(
            !rendered.contains("R20k") && !rendered.contains("CH97%"),
            "clearing drops the restored metrics: {rendered}"
        );
    }

    #[test]
    fn context_section_set_context_request_zero_footprint_is_a_clear() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new().total_tokens(Some(84_000)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });
        sidebar.update(SidebarMessage::SetContextRequest {
            usage: Some(TokenUsage::default()),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(!rendered.contains('%'), "body: {rendered}");
        assert!(!rendered.contains("R84k"), "body: {rendered}");
    }

    /// A restored footprint larger than the window cannot describe one request
    /// — rows written before the reply carried a per-request payload stored the
    /// run's aggregate — so it restores as unknown instead of pinning the
    /// occupancy at the ceiling.
    #[test]
    fn context_section_set_context_request_drops_a_footprint_past_the_window() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new().total_tokens(Some(84_000)),
            cost: 0.0,
            context_tokens: Some(84_000),
        });
        sidebar.update(SidebarMessage::SetContextRequest {
            usage: Some(
                TokenUsage::new()
                    .input_tokens(Some(900_000))
                    .output_tokens(Some(1_000))
                    .total_tokens(Some(901_000)),
            ),
        });
        let rendered = text(sidebar.rendered_lines());
        assert!(rendered.contains("200k"), "the window stays: {rendered}");
        assert!(!rendered.contains('%'), "no occupancy: {rendered}");
        assert!(!rendered.contains("R900k"), "no read metrics: {rendered}");
    }

    fn counts(errors: usize, warnings: usize, infos: usize, hints: usize) -> DiagnosticCounts {
        DiagnosticCounts {
            errors,
            warnings,
            infos,
            hints,
        }
    }

    fn lsp_status(name: &str, status: ServerStatus, diagnostics: DiagnosticCounts) -> LspStatus {
        LspStatus {
            name: name.to_string(),
            language: name.to_string(),
            status,
            diagnostics,
            error: None,
        }
    }

    /// A peak/off-peak fixture: provider-wide 09:00–12:00 UTC windows, no
    /// exempt days.
    fn peak_schedule() -> shuvarie_core::peaks::PeakSchedule {
        let provider: selune::Provider = serde_json::from_value(serde_json::json!({
            "name": "Test",
            "id": "test",
            "peaks": { "periods": [{ "start": "09:00", "end": "12:00" }] },
            "models": [{
                "id": "m",
                "modelCode": "test-org/m",
                "name": "M",
                "reasoning": false,
                "attachment": false,
                "limit": {},
                "cost": {}
            }]
        }))
        .expect("fixture provider");
        shuvarie_core::peaks::PeakSchedule::resolve(&provider, "m").expect("fixture schedule")
    }

    /// 2025-06-09 is a Monday; the fixture windows are UTC, so these instants
    /// read as `10:30`, `13:00` and `02:30` on that day.
    fn utc(hour: u64, minute: u64) -> std::time::SystemTime {
        const MONDAY: u64 = 1_749_427_200;
        std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(MONDAY + hour * 3600 + minute * 60)
    }

    #[test]
    fn context_section_shows_the_peak_countdown() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: None,
            peaks: Some(peak_schedule()),
        });
        assert!(sidebar.has_peak_schedule());
        let rendered = text(sidebar.rendered_lines());
        assert!(
            rendered.contains("Peak ends in ") || rendered.contains("Off-Peak ends in "),
            "body: {rendered}"
        );
    }

    #[test]
    fn context_section_hides_the_peak_countdown_without_a_schedule() {
        let sidebar = Sidebar::new();
        assert!(!sidebar.has_peak_schedule());
        let rendered = text(sidebar.rendered_lines());
        assert!(!rendered.contains("ends in"), "body: {rendered}");
    }

    #[test]
    fn peak_countdown_reads_the_phase_and_the_time_left() {
        let mut display = super::context::ContextDisplay::new();
        display.set_peaks(Some(peak_schedule()));
        display.refresh_peak_at(utc(10, 30));
        let mut lines = Vec::new();
        display.view(&mut lines);
        let rendered = text(&lines);
        assert!(rendered.contains("Peak ends in 1h 30m"), "body: {rendered}");

        // Past the window's close the countdown flips to the next opening,
        // 09:00 the following day.
        display.refresh_peak_at(utc(13, 0));
        let mut lines = Vec::new();
        display.view(&mut lines);
        let rendered = text(&lines);
        assert!(
            rendered.contains("Off-Peak ends in 20h"),
            "body: {rendered}"
        );
    }

    #[test]
    fn peak_label_is_red_and_off_peak_label_is_green() {
        let mut display = super::context::ContextDisplay::new();
        display.set_peaks(Some(peak_schedule()));

        let label_span = |display: &mut super::context::ContextDisplay| {
            let mut lines = Vec::new();
            display.view(&mut lines);
            let line = lines
                .iter()
                .find(|l| text(std::slice::from_ref(l)).contains("ends in "))
                .expect("a countdown line");
            line.spans[0].clone()
        };

        // 10:30 UTC is inside the 09:00–12:00 fixture window.
        display.refresh_peak_at(utc(10, 30));
        let peak = label_span(&mut display);
        assert_eq!(peak.content, "  Peak", "leading indent stays on the line");
        assert_eq!(
            peak.style.fg,
            Some(theme::error()),
            "peak reads as an alarm"
        );
        assert!(
            peak.style.add_modifier.contains(Modifier::BOLD),
            "the phase label is bold: {:?}",
            peak.style
        );

        // Past the window's close the same span turns green.
        display.refresh_peak_at(utc(13, 0));
        let off_peak = label_span(&mut display);
        assert_eq!(off_peak.content, "  Off-Peak");
        assert_eq!(off_peak.style.fg, Some(theme::success()));
        assert!(off_peak.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn collapsed_peak_label_is_colored_too() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: None,
            peaks: Some(peak_schedule()),
        });
        let line = sidebar.collapsed_line(200);
        let label = line
            .spans
            .iter()
            .find(|s| s.content.contains("Peak"))
            .expect("a phase label span");
        // The collapsed line renders the phase the wall clock is in, so the
        // expectation follows the label it carries rather than the time of day.
        let expected = if label.content.contains("Off-Peak") {
            theme::success()
        } else {
            theme::error()
        };
        assert_eq!(label.style.fg, Some(expected));
        assert!(label.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn peak_countdown_is_the_last_context_line() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: Some(peak_schedule()),
        });
        let lines = sidebar.rendered_lines();
        let position = |needle: &str| {
            lines
                .iter()
                .position(|l| text(std::slice::from_ref(l)).contains(needle))
        };
        let cost = position("Cost $");
        let ends = position("ends in ");
        assert!(cost.is_some(), "body: {}", text(lines));
        assert!(ends.is_some(), "body: {}", text(lines));
        assert!(ends > cost, "countdown follows cost: {}", text(lines));
    }

    #[test]
    fn collapsed_line_carries_the_peak_countdown() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: None,
            peaks: Some(peak_schedule()),
        });
        let line = text(std::slice::from_ref(&sidebar.collapsed_line(200)));
        assert!(line.contains("ends in "), "line: {line:?}");
    }

    #[test]
    fn collapsed_follows_width_by_default() {
        let sidebar = Sidebar::new();
        assert!(sidebar.collapsed_at(79), "below the threshold collapses");
        assert!(!sidebar.collapsed_at(80), "at the threshold stays expanded");
    }

    #[test]
    fn collapsed_pref_expands_everywhere() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetPref {
            pref: SidebarPref::Expanded,
        });
        assert!(!sidebar.collapsed_at(0));
        assert!(!sidebar.collapsed_at(40));
    }

    #[test]
    fn collapsed_pref_collapses_everywhere() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetPref {
            pref: SidebarPref::Collapsed,
        });
        assert!(sidebar.collapsed_at(0));
        assert!(sidebar.collapsed_at(200));
    }

    #[test]
    fn toggle_overrides_until_pref_reset() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetWidth { cols: 200 });
        sidebar.update(SidebarMessage::Toggle);
        assert!(sidebar.collapsed_at(200), "expanded + toggle collapses");
        sidebar.update(SidebarMessage::Toggle);
        assert!(!sidebar.collapsed_at(200), "toggle back expands");
        sidebar.update(SidebarMessage::SetPref {
            pref: SidebarPref::Auto,
        });
        assert!(!sidebar.collapsed_at(200), "pref reset clears the override");
    }

    #[test]
    fn toggle_on_narrow_screen_expands() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetWidth { cols: 40 });
        sidebar.update(SidebarMessage::Toggle);
        assert!(!sidebar.collapsed_at(40));
    }

    #[test]
    fn map_event_toggles_on_ctrl_w() {
        let sidebar = Sidebar::new();
        let keys = KeyMap::default();
        let key = KeyEvent::new(KeyCode::Char('w'), termina::event::Modifiers::CONTROL);
        assert!(matches!(
            sidebar.map_event(&keys, &key),
            Some(SidebarMessage::Toggle)
        ));
        let release = KeyEvent {
            kind: termina::event::KeyEventKind::Release,
            ..KeyEvent::new(KeyCode::Char('w'), termina::event::Modifiers::CONTROL)
        };
        assert!(sidebar.map_event(&keys, &release).is_none());
        let plain = KeyEvent::new(KeyCode::Char('w'), termina::event::Modifiers::empty());
        assert!(sidebar.map_event(&keys, &plain).is_none());
    }

    #[test]
    fn collapsed_line_shows_context_and_lsp_not_skills() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .input_tokens(Some(10_100))
                .output_tokens(Some(12_300)),
            cost: 0.125,
            context_tokens: Some(84_000),
        });
        sidebar.update(SidebarMessage::SetTodos { done: 2, total: 5 });
        sidebar.update(SidebarMessage::UpdateSkills {
            skills: vec![Skill {
                name: "ratatui".into(),
                path: "/skills/ratatui".into(),
                description: String::new(),
                tags: Vec::new(),
                category: None,
                global: false,
                disable_model_invocation: false,
                builtin: None,
            }],
            warnings: Vec::new(),
        });
        sidebar.update(SidebarMessage::UpdateLsp {
            servers: vec![
                lsp_status("rust-analyzer", ServerStatus::Running, counts(1, 2, 3, 0)),
                lsp_status("gopls", ServerStatus::Stopped, counts(0, 0, 0, 0)),
            ],
        });
        let line = sidebar.collapsed_line(200);
        let rendered: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(rendered.contains("↑10.1k ↓12.3k"), "body: {rendered}");
        assert!(rendered.contains("84k/200k (42%)"), "body: {rendered}");
        assert!(rendered.contains("R10.1k"), "body: {rendered}");
        assert!(!rendered.contains("CH"), "body: {rendered}");
        assert!(rendered.contains("$0.12"), "body: {rendered}");
        assert!(
            rendered.contains("✓ rust-analyzer ✗1 ⚠2 ℹ3"),
            "body: {rendered}"
        );
        assert!(rendered.contains("○ gopls"), "body: {rendered}");
        assert!(!rendered.contains("Skills"), "body: {rendered}");
        assert!(!rendered.contains("Todos"), "body: {rendered}");
    }

    #[test]
    fn collapsed_line_shows_read_and_cache_hit_between_window_and_cost() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateConfig {
            context_length: Some(200_000),
            peaks: None,
        });
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(20_200))
                .input_tokens(Some(600))
                .output_tokens(Some(200))
                .cached_input_tokens(Some(19_400)),
            cost: 0.125,
            context_tokens: Some(84_000),
        });
        let line = sidebar.collapsed_line(200);
        let rendered: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(
            rendered.contains("84k/200k (42%) R20k CH97% $0.12"),
            "body: {rendered}"
        );
    }

    #[test]
    fn collapsed_line_omits_lsp_when_disabled_or_empty() {
        let mut sidebar = Sidebar::new();
        sidebar.lsp_enabled = false;
        sidebar.lsp_servers = vec![lsp_status(
            "rust-analyzer",
            ServerStatus::Running,
            counts(0, 0, 0, 0),
        )];
        let line = sidebar.collapsed_line(200);
        let rendered: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(!rendered.contains("rust-analyzer"), "body: {rendered}");

        let sidebar = Sidebar::new();
        let line = sidebar.collapsed_line(200);
        let rendered: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(!rendered.contains("│"), "body: {rendered}");
    }

    #[test]
    fn collapsed_line_truncates_to_width() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateLsp {
            servers: vec![
                lsp_status(
                    "rust-analyzer-with-a-long-name",
                    ServerStatus::Running,
                    counts(0, 0, 0, 0),
                ),
                lsp_status(
                    "gopls-and-another-long-server-name",
                    ServerStatus::Running,
                    counts(0, 0, 0, 0),
                ),
            ],
        });
        let line = sidebar.collapsed_line(30);
        let rendered: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(rendered.chars().count() == 30, "body: {rendered}");
        assert!(rendered.ends_with('…'), "body: {rendered}");
    }

    #[test]
    fn workspace_section_renders_path_branch_above_context() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetWorkspace {
            workspace: WorkspaceInfo {
                path: "/home/user/repos/shuvarie".into(),
                home: Some("/home/user".into()),
                branch: Some("main".into()),
            },
        });
        let lines = sidebar.rendered_lines();
        let pos = |needle: &str| {
            lines
                .iter()
                .position(|l| text(std::slice::from_ref(l)).contains(needle))
        };
        let path = pos("~/repos/shuvarie");
        let branch = pos("⎇ main");
        let context = pos("Context");
        assert!(context.is_some(), "body: {}", text(lines));
        let (path, branch, context) = (
            path.expect("path line"),
            branch.expect("branch line"),
            context.expect("context header"),
        );
        assert!(path < branch && branch < context, "order: {}", text(lines));
        assert_eq!(
            lines[path].spans.last().map(|s| s.style.fg),
            Some(Some(theme::text())),
            "current dir renders bright: {:?}",
            lines[path]
        );
        assert_eq!(
            lines[path].spans.first().map(|s| s.style.fg),
            Some(Some(theme::text_dim())),
            "ancestors are dimmed: {:?}",
            lines[path]
        );
    }

    #[test]
    fn workspace_section_hidden_when_unset() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SpinnerUpdate);
        let rendered = text(sidebar.rendered_lines());
        assert!(!rendered.contains('~'), "body: {rendered}");
        assert!(!rendered.contains("⎇"), "body: {rendered}");
        assert!(rendered.starts_with("Context"), "body: {rendered}");
    }

    #[test]
    fn workspace_line_joins_path_and_branch_for_the_footer() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetWorkspace {
            workspace: WorkspaceInfo {
                path: "/home/user/repos/shuvarie".into(),
                home: Some("/home/user".into()),
                branch: Some("main".into()),
            },
        });
        let line = sidebar.workspace_line(200);
        let rendered: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(rendered, "~/repos/shuvarie ⎇ main");

        let line = sidebar.workspace_line(12);
        let rendered: String = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(rendered, "~/sh… ⎇ main");

        let sidebar = Sidebar::new();
        assert!(sidebar.workspace_line(80).spans.is_empty());
    }

    #[test]
    fn branch_changed_message_rereads_the_head() {
        use crate::tui::workspace::testing::seed_git_repo;

        let dir = tempfile::tempdir().expect("tempdir");
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetWorkspace {
            workspace: WorkspaceInfo {
                path: dir.path().to_path_buf(),
                home: None,
                branch: None,
            },
        });
        assert!(
            !text(sidebar.rendered_lines()).contains("⎇"),
            "unset: no branch"
        );

        seed_git_repo(dir.path(), "turn-branch");
        sidebar.update(SidebarMessage::BranchChanged);
        assert!(
            text(sidebar.rendered_lines()).contains("⎇ turn-branch"),
            "refreshed: {}",
            text(sidebar.rendered_lines())
        );
    }
}

#[cfg(test)]
mod scene_tests {
    use super::*;

    fn text<'a, I: IntoIterator<Item = &'a Line<'static>>>(lines: I) -> String {
        lines
            .into_iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.clone())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn set_scene_renders_a_scene_line_below_the_workspace() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetWorkspace {
            workspace: WorkspaceInfo {
                path: "/home/user/repos/proj".into(),
                home: Some("/home/user".into()),
                branch: None,
            },
        });
        sidebar.update(SidebarMessage::SetScene {
            name: Some("Plan".into()),
        });
        let body = text(sidebar.rendered_lines());
        assert!(body.contains("⌗ Plan"), "body: {body}");

        // The built-in Default hides the line.
        sidebar.update(SidebarMessage::SetScene { name: None });
        let body = text(sidebar.rendered_lines());
        assert!(!body.contains("⌗"), "body: {body}");
    }

    #[test]
    fn scene_appears_on_the_collapsed_workspace_line() {
        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetWorkspace {
            workspace: WorkspaceInfo {
                path: "~/proj".into(),
                home: None,
                branch: None,
            },
        });
        sidebar.update(SidebarMessage::SetScene {
            name: Some("Plan".into()),
        });
        let line = sidebar.workspace_line(200);
        let rendered: String = line.spans.iter().map(|s| s.content.clone()).collect();
        assert!(rendered.contains("⌗ Plan"), "line: {rendered}");
    }

    /// (fg, bg) of every span, for palette comparisons.
    fn fg_bgs(lines: &[Line<'static>]) -> Vec<(Option<Color>, Option<Color>)> {
        lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| (s.style.fg, s.style.bg)))
            .collect()
    }

    #[test]
    fn theme_changed_rebuilds_cached_lines_with_the_new_palette() {
        struct Restore(shuvarie_core::ThemeColors);
        impl Drop for Restore {
            fn drop(&mut self) {
                theme::set(self.0);
            }
        }
        let _lock = theme::lock_for_tests();
        let original = theme::current();
        let _restore = Restore(original);

        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::SetTodos { done: 1, total: 2 });
        let body = text(sidebar.rendered_lines());
        let palette = fg_bgs(sidebar.rendered_lines());
        assert!(sidebar.rendered_lines().iter().any(|l| !l.spans.is_empty()));

        // No palette change: the rebuild is a stable no-op.
        sidebar.update(SidebarMessage::ThemeChanged);
        assert_eq!(text(sidebar.rendered_lines()), body);
        assert_eq!(fg_bgs(sidebar.rendered_lines()), palette);

        // A new palette plus the broadcast: same content, new colors.
        let storm = shuvarie_core::ThemeColors::tokyo_night_storm();
        assert_ne!(
            theme::current(),
            storm,
            "the test depends on distinct palettes"
        );
        theme::set(storm);
        sidebar.update(SidebarMessage::ThemeChanged);
        assert_eq!(text(sidebar.rendered_lines()), body, "content unchanged");
        assert_ne!(
            fg_bgs(sidebar.rendered_lines()),
            palette,
            "the cached lines repaint with the new palette"
        );
    }

    /// The effective fg of the line whose trimmed text is exactly `needle`:
    /// the line-level style's fg, falling back to its sole span's.
    fn line_fgs(lines: &[Line<'static>], needle: &str) -> Vec<Option<Color>> {
        lines
            .iter()
            .filter(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .trim()
                    == needle
            })
            .map(|l| {
                l.style
                    .fg
                    .or_else(|| l.spans.first().and_then(|s| s.style.fg))
            })
            .collect()
    }

    #[test]
    fn context_section_repaints_with_the_tui_palette() {
        struct Restore(shuvarie_core::ThemeColors);
        impl Drop for Restore {
            fn drop(&mut self) {
                theme::set(self.0);
            }
        }
        let _lock = theme::lock_for_tests();
        let original = theme::current();
        let _restore = Restore(original);

        let mut sidebar = Sidebar::new();
        sidebar.update(SidebarMessage::UpdateUsage {
            usage: TokenUsage::new()
                .total_tokens(Some(22_400))
                .input_tokens(Some(10_100))
                .output_tokens(Some(12_300)),
            cost: 0.125,
            context_tokens: None,
        });

        // The Context section's title runs on the swappable TUI accent (not
        // the highlight crate's static palette), so a theme swap repaints it.
        let defaults = line_fgs(sidebar.rendered_lines(), "Context");
        assert_eq!(
            defaults,
            vec![Some(Color::Rgb(212, 175, 95))],
            "the Context title carries Faerun's accent"
        );
        let usage = line_fgs(sidebar.rendered_lines(), "↑10.1k ↓12.3k");
        assert_eq!(
            usage,
            vec![Some(Color::Rgb(128, 120, 104))],
            "the usage line carries Faerun's text_dim"
        );

        let storm = shuvarie_core::ThemeColors::tokyo_night_storm();
        theme::set(storm);
        sidebar.update(SidebarMessage::ThemeChanged);
        assert_eq!(
            line_fgs(sidebar.rendered_lines(), "Context"),
            vec![Some(Color::Rgb(122, 162, 247))],
            "the Context title repaints with the new accent"
        );
        assert_eq!(
            line_fgs(sidebar.rendered_lines(), "↑10.1k ↓12.3k"),
            vec![Some(Color::Rgb(169, 177, 214))],
            "the usage line repaints with the new text_dim"
        );
    }
}
